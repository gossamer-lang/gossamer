//! Goroutine stacks through `gos build --release`: a goroutine starts on a
//! short stack, so every walk the runtime makes over a deeply nested value
//! has to continue on a large one, and a program has to hold far more
//! goroutines than it could give a whole stack each.

#![allow(missing_docs)]

use std::env;
use std::process::Command;

const PROGRAM: &str = r#"
use std::{encoding::json, time}
use std::sync::AtomicI64

static WOKEN: AtomicI64 = AtomicI64::new(0)

enum List {
    Cons(i64, List)
    Nil
}

#[derive(PartialOrd, Ord)]
struct Tree {
    value: i64
    kids: Vec<Tree>
}

fn list(n: i64) -> List {
    let mut l = List::Nil
    for i in 0..n { l = List::Cons(i, l) }
    l
}

fn chain(levels: i64) -> Tree {
    let mut t = Tree { value: 0, kids: #[] }
    for i in 1..levels { t = Tree { value: i, kids: #[t] } }
    t
}

fn main() {
    let dropped = spawn(|| { let t = chain(200000); t.value })
    let equal = spawn(|| chain(20000) == chain(20000))
    let ordered = spawn(|| chain(20000) < chain(20001))
    let printed = spawn(|| f"{chain(20000)}".len())
    let encoded = spawn(|| json::encode(chain(100000)).unwrap().len())
    let keyed = spawn(|| { let m = {list(200000): 1}; m.len() })
    println(f"dropped {dropped.join().unwrap()}")
    println(f"equal {equal.join().unwrap()}")
    println(f"ordered {ordered.join().unwrap()}")
    println(f"printed {printed.join().unwrap()}")
    println(f"encoded {encoded.join().unwrap()}")
    println(f"keyed {keyed.join().unwrap()}")

    let mut sleepers = #[]
    for i in 0..150000 {
        sleepers.push(spawn(|| {
            time::sleep(time::Duration::from_millis(400))
            WOKEN.fetch_add(1)
        }))
    }
    for s in sleepers { let _ = s.join() }
    println(f"woken {WOKEN.load()}")
}
"#;

#[test]
fn deep_values_and_many_goroutines_run_in_a_release_build() {
    let dir = env::temp_dir().join(format!("gos-goroutine-stacks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    let src = dir.join("goroutine_stacks.gos");
    std::fs::write(&src, PROGRAM).expect("write the program");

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
    let run = Command::new(dir.join("goroutine_stacks"))
        .output()
        .expect("run release binary");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        run.status.success(),
        "release binary exited {:?}: stderr={}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "dropped 199999\nequal true\nordered true\nprinted 628890\nencoded 2488890\n\
         keyed 1\nwoken 150000\n"
    );
}
