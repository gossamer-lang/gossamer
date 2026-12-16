//! `sync::RwLock<T>` through `gos build --release`: a release build of the
//! `RwLock` fixture prints what the VM prints, for values of several types,
//! readers and writers in goroutines, and a `with_write` that panics.

#![allow(missing_docs)]

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn release_transcript(fixture: &str, binary: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let src = root.join("feature-testing-examples").join(fixture);
    let dir = env::temp_dir().join(format!(
        "gos-rwlock-release-{}-{binary}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");

    let built = Command::new(env!("CARGO_BIN_EXE_gos"))
        .args(["build", "--release", "--out-dir"])
        .arg(&dir)
        .arg(&src)
        .output()
        .expect("spawn gos build");
    assert!(
        built.status.success(),
        "gos build --release failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    let run = Command::new(dir.join(binary))
        .output()
        .expect("run release binary");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        run.status.success(),
        "release binary exited {:?}: stderr={}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr)
    );
    String::from_utf8_lossy(&run.stdout).into_owned()
}

/// What the bytecode VM prints for the same fixture.
fn vm_transcript(fixture: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let run = Command::new(env!("CARGO_BIN_EXE_gos"))
        .arg("run")
        .arg(root.join("feature-testing-examples").join(fixture))
        .output()
        .expect("spawn gos run");
    assert!(run.status.success(), "gos run failed");
    String::from_utf8_lossy(&run.stdout).into_owned()
}

#[test]
fn rwlock_values_run_in_a_release_build() {
    let fixture = "sync_rwlock_values.gos";
    assert_eq!(
        release_transcript(fixture, "sync_rwlock_values"),
        vm_transcript(fixture)
    );
}
