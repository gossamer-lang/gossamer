#![allow(missing_docs)]

// An iterator operation called on a collection is refused with the step it
// lacks: `.iter()` first.

use std::path::PathBuf;
use std::process::Command;

fn check(name: &str, source: &str) -> String {
    let dir = std::env::temp_dir().join(format!("gos-iter-hint-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.gos");
    std::fs::write(&file, source).unwrap();
    let out = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_gos")))
        .arg("check")
        .arg(&file)
        .output()
        .expect("spawn gos check");
    let _ = std::fs::remove_dir_all(&dir);
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn collect_on_a_collection_points_at_iter() {
    let vec = check(
        "vec",
        "fn main() {\n    let xs = #[1, 2, 3]\n    let ys: Vec<i64> = xs.collect()\n    println(ys.len())\n}\n",
    );
    assert!(vec.contains("GT0002"), "{vec}");
    assert!(
        vec.contains("take `.iter()` first, as in `xs.iter().map(f).collect()`"),
        "{vec}"
    );
    let map = check(
        "map",
        "fn main() {\n    let m = { \"a\": 1 }\n    let pairs: Vec<(String, i64)> = m.collect()\n    println(pairs.len())\n}\n",
    );
    assert!(map.contains("take `.iter()` first"), "{map}");
}
