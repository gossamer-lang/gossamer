//! A frame inside a module assembled into the program is reported at that
//! module's own file and line, on the VM and in a debug build.

use std::path::PathBuf;
use std::process::Command;

fn gos_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

#[test]
fn a_panic_in_a_sibling_module_names_that_file_and_line() {
    let dir = std::env::temp_dir().join(format!("gos-origin-frames-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("create project");
    std::fs::write(
        dir.join("project.toml"),
        "[project]\nid = \"example.com/frames\"\nversion = \"0.1.0\"\nentry = \"src/main.gos\"\n",
    )
    .expect("write manifest");
    std::fs::write(
        dir.join("src").join("main.gos"),
        "use util\n\nfn main() {\n    println(\"start\")\n    let v = util::pick(#[1, 2, 3], 7)\n    println(\"unreachable {}\", v)\n}\n",
    )
    .expect("write main");
    std::fs::write(
        dir.join("src").join("util.gos"),
        "// helpers\n\npub fn pick(xs: Vec<i64>, i: i64) -> i64 {\n    let doubled = i * 2\n    xs[doubled]\n}\n",
    )
    .expect("write util");

    let vm = Command::new(gos_bin())
        .current_dir(&dir)
        .env("GOSSAMER_CACHE_DIR", dir.join("cache"))
        .args(["run", "."])
        .output()
        .expect("gos run");
    let vm_stderr = String::from_utf8_lossy(&vm.stderr).into_owned();
    assert!(
        vm_stderr.contains("util::pick") && vm_stderr.contains("util.gos:5"),
        "{vm_stderr}"
    );

    let build = Command::new(gos_bin())
        .current_dir(&dir)
        .env("GOSSAMER_CACHE_DIR", dir.join("cache"))
        .args(["build"])
        .output()
        .expect("gos build");
    let stdout = String::from_utf8_lossy(&build.stdout).into_owned();
    assert!(
        build.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let binary = stdout
        .lines()
        .find_map(|line| {
            let (_, rest) = line.split_once("native executable at ")?;
            Some(PathBuf::from(rest.split(" (target").next()?.trim()))
        })
        .unwrap_or_else(|| panic!("no artifact path in: {stdout}"));
    let native = Command::new(&binary).output().expect("run the artifact");
    let native_stderr = String::from_utf8_lossy(&native.stderr).into_owned();
    // Both tiers name each file by its path inside the project.
    let stack = "  call stack (outermost first):\n    at main (src/main.gos:5:13)\n    at util::pick (src/util.gos:5:5)\n";
    assert!(native_stderr.contains(stack), "{native_stderr}");
    assert!(vm_stderr.contains(stack), "{vm_stderr}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_panic_in_a_loop_body_statement_names_that_statement() {
    let dir = std::env::temp_dir().join(format!("gos-loop-frames-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    let src = dir.join("poke.gos");
    std::fs::write(
        &src,
        "fn poke(fb: &mut [u8], at: i64) {\n    let mut k = 0\n    while k < 1 {\n        fb[at] = 7\n        k += 1\n    }\n}\n\nfn main() {\n    let mut fb = #[0u8; 4]\n    poke(&mut fb, 1)\n    poke(&mut fb, 4)\n}\n",
    )
    .expect("write source");
    for (tier, jit) in [("vm", "0"), ("jit", "1")] {
        let run = Command::new(gos_bin())
            .current_dir(&dir)
            .env("GOSSAMER_CACHE_DIR", dir.join("cache"))
            .env("GOS_JIT", jit)
            .env("GOSSAMER_JIT_THRESHOLD", "1")
            .args(["run", "poke.gos"])
            .output()
            .expect("gos run");
        let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
        assert!(
            stderr.contains("    at poke (poke.gos:4:9)\n"),
            "{tier}: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
