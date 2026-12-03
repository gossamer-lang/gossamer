//! The JIT compiles a print of a recursive type whose variant carries many
//! copies of itself in time proportional to the type, not to the paths
//! through it.

#![allow(missing_docs)]

use std::process::{Command, Stdio};
use std::time::Duration;

use wait_timeout::ChildExt;

/// How long the run may take before the compile counts as stuck walking the
/// type. The program itself finishes in milliseconds.
const LIVENESS_BOUND: Duration = Duration::from_mins(1);

const PROGRAM: &str = "enum Tree {
    Node(Tree, Tree, Tree, Tree, Tree, Tree, Tree, Tree, Tree, Tree, Tree, Tree, Tree, Tree, Tree, Tree)
    Leaf(i64)
}

fn show(n: i64) {
    let trees = #[Tree::Leaf(n)]
    println(f\"{trees.len()} {trees}\")
}

fn main() {
    for i in 0..3 { show(i) }
}
";

#[test]
fn printing_a_wide_recursive_type_compiles_promptly_under_the_jit() {
    let dir = std::env::temp_dir().join(format!("gos-jit-wide-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let file = dir.join("main.gos");
    std::fs::write(&file, PROGRAM).expect("write program");
    let mut child = Command::new(env!("CARGO_BIN_EXE_gos"))
        .env("GOSSAMER_JIT_PROMOTE_ALL", "1")
        .arg("run")
        .arg(&file)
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
        let _ = std::fs::remove_dir_all(&dir);
        panic!("the JIT did not finish compiling the print");
    }
    let output = child.wait_with_output().expect("collect output");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "1 #[Leaf(0)]\n1 #[Leaf(1)]\n1 #[Leaf(2)]\n",
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
