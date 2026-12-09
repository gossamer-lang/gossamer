//! `gos test` counts the assertions a test's goroutines make toward that
//! test, and a check that fails in one fails the test with its message.

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn gos_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

const SOURCE: &str = r#"use std::testing

fn add(a: i64, b: i64) -> i64 { a + b }

#[cfg(test)]
mod tests {
    use std::testing

    #[test]
    fn check_in_goroutine_fails() {
        let _ = cohort {
            let worker = spawn(|| {
                let _ = testing::check_eq(super::add(1, 1), 3, "goroutine sum")
            })
            let _ = worker.join()
        }
    }

    #[test]
    fn check_in_goroutine_passes() {
        let _ = cohort {
            let worker = spawn(|| {
                let _ = testing::check(super::add(1, 1) == 2, "goroutine sum")
            })
            let _ = worker.join()
        }
    }
}

fn main() {}
"#;

#[test]
fn checks_in_a_tests_goroutines_count_toward_that_test() {
    let dir = std::env::temp_dir().join(format!("gos-test-tally-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("tally.gos");
    std::fs::write(&path, SOURCE).unwrap();
    let out = Command::new(gos_bin())
        .arg("test")
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .expect("gos test runs");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !out.status.success(),
        "a failing check passed the suite: {stdout}"
    );
    assert!(
        stdout.contains(
            "FAIL check_in_goroutine_fails: 1 assertion(s) failed - check_eq: goroutine sum: \
             left=2, right=3"
        ),
        "the goroutine's failed check was not reported: {stdout}"
    );
    assert!(
        stdout.contains("PASS check_in_goroutine_passes (1 assertion"),
        "the goroutine's passing check was not counted: {stdout}"
    );
}
