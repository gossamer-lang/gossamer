//! `[[bin]]` programs beside a library in one package.
//!
//! Each program reaches the package's library by the library's name, takes
//! the other sources of its directory as modules (but not the other
//! programs' entries), and is built, run, checked, and tested as a unit of
//! its own.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn gos_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

fn package(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gos-bin-targets-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (file, text) in [
        (
            "project.toml",
            "[project]\nid = \"example.com/kit\"\nversion = \"0.1.0\"\n\n[lib]\nname = \"kit\"\n\n\
             [[bin]]\nname = \"greet\"\n\n[[bin]]\nname = \"count\"\npath = \"tools/count.gos\"\n",
        ),
        ("src/lib.gos", "pub fn hello() -> String { \"hello\" }\n"),
        (
            "src/bin/greet.gos",
            "use {kit, words}\n\nfn main() {\n    println(f\"{kit::hello()} {words::name()}\")\n}\n\n\
             #[cfg(test)]\nmod tests {\n    #[test]\n    fn the_library_greets() {\n        assert_eq(kit::hello(), \"hello\")\n    }\n}\n",
        ),
        (
            "src/bin/words.gos",
            "pub fn name() -> String { \"world\" }\n",
        ),
        (
            "tools/count.gos",
            "use {kit, std::env}\n\nfn main() {\n    println(f\"{kit::hello().len()} {env::args().len()}\")\n}\n",
        ),
    ] {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().expect("a file has a folder"))
            .expect("create folder");
        std::fs::write(path, text).expect("write fixture");
    }
    dir
}

fn gos(dir: &Path, args: &[&str]) -> Output {
    Command::new(gos_binary())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run gos")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn run_takes_a_program_by_name_and_asks_when_several_exist() {
    let dir = package("run");
    let greet = gos(&dir, &["run", "--bin", "greet"]);
    assert!(greet.status.success(), "{}", text(&greet));
    assert_eq!(String::from_utf8_lossy(&greet.stdout), "hello world\n");
    let count = gos(&dir, &["run", "--bin", "count", "a", "b"]);
    assert!(count.status.success(), "{}", text(&count));
    assert_eq!(String::from_utf8_lossy(&count.stdout), "5 2\n");
    let unnamed = gos(&dir, &["run"]);
    assert!(!unnamed.status.success());
    assert!(text(&unnamed).contains("greet, count") && text(&unnamed).contains("--bin"));
    let unknown = gos(&dir, &["run", "--bin", "nope"]);
    assert!(!unknown.status.success());
    assert!(
        text(&unknown).contains("no program named \"nope\""),
        "{}",
        text(&unknown)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn build_makes_every_program_under_its_own_name() {
    let dir = package("build");
    let built = gos(&dir, &["build"]);
    assert!(built.status.success(), "{}", text(&built));
    let exe = |name: &str| dir.join("target").join("debug").join(name);
    let greet = Command::new(exe("greet")).output().expect("run greet");
    assert_eq!(String::from_utf8_lossy(&greet.stdout), "hello world\n");
    let count = Command::new(exe("count"))
        .arg("x")
        .output()
        .expect("run count");
    assert_eq!(String::from_utf8_lossy(&count.stdout), "5 1\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_and_test_cover_each_program() {
    let dir = package("check");
    let checked = gos(&dir, &["check"]);
    assert!(checked.status.success(), "{}", text(&checked));
    assert!(
        text(&checked).contains("check: 3 files ok"),
        "{}",
        text(&checked)
    );
    let tested = gos(&dir, &["test"]);
    assert!(tested.status.success(), "{}", text(&tested));
    assert!(
        text(&tested).contains("the_library_greets"),
        "{}",
        text(&tested)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_integration_test_reaches_the_library_by_name() {
    let dir = package("integration");
    std::fs::create_dir_all(dir.join("tests")).expect("create tests folder");
    // A library module reaching the library root through `crate::` keeps
    // meaning the library when a test uses it.
    std::fs::write(
        dir.join("src/greeting.gos"),
        "/// Twice the greeting.\npub fn twice() -> String { crate::hello() + crate::hello() }\n",
    )
    .expect("write library module");
    std::fs::write(
        dir.join("tests/api.gos"),
        "use kit\n\n#[test]\nfn the_library_answers_its_callers() {\n    assert_eq(kit::hello(), \"hello\")\n    assert_eq(kit::greeting::twice(), \"hellohello\")\n}\n",
    )
    .expect("write integration test");
    let bare = gos(&dir, &["test"]);
    assert!(bare.status.success(), "{}", text(&bare));
    assert!(
        text(&bare).contains("the_library_answers_its_callers"),
        "{}",
        text(&bare)
    );
    assert!(
        text(&bare).contains("the_library_greets"),
        "{}",
        text(&bare)
    );
    let named = gos(&dir, &["test", "tests/api.gos"]);
    assert!(named.status.success(), "{}", text(&named));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn whole_project_commands_cover_the_integration_tests() {
    let dir = package("sweep");
    let write = |file: &str, text: &str| {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().expect("a file has a folder"))
            .expect("create folder");
        std::fs::write(path, text).expect("write fixture");
    };
    write(
        "tests/api.gos",
        "use kit\n\n#[test]\nfn greets() {\n    assert_eq(kit::hello(), \"hello\")\n}\n",
    );
    write("vendor/dep/src/lib.gos", "pub fn   untidy()   {}\n");
    let checked = gos(&dir, &["check"]);
    assert!(checked.status.success(), "{}", text(&checked));
    assert!(
        text(&checked).contains("check: 4 files ok"),
        "{}",
        text(&checked)
    );
    let tidy = gos(&dir, &["fmt", "--check"]);
    assert!(tidy.status.success(), "{}", text(&tidy));
    write("tests/ugly.gos", "#[test]\nfn   ugly() { assert(true) }\n");
    let untidy = gos(&dir, &["fmt", "--check"]);
    assert!(!untidy.status.success(), "{}", text(&untidy));
    assert!(text(&untidy).contains("ugly.gos"), "{}", text(&untidy));
    std::fs::remove_file(dir.join("tests/ugly.gos")).expect("remove ugly");
    write(
        "tests/broken.gos",
        "use kit\n\n#[test]\nfn broken() {\n    kit::nope()\n}\n",
    );
    let broken = gos(&dir, &["check"]);
    assert!(!broken.status.success(), "{}", text(&broken));
    assert!(text(&broken).contains("nope"), "{}", text(&broken));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_declared_program_without_its_file_is_named() {
    let dir = package("missing");
    let manifest = dir.join("project.toml");
    let mut text_now = std::fs::read_to_string(&manifest).expect("read manifest");
    text_now.push_str("\n[[bin]]\nname = \"ghost\"\n");
    std::fs::write(&manifest, text_now).expect("write manifest");
    let built = gos(&dir, &["build"]);
    assert!(!built.status.success());
    assert!(
        text(&built).contains("[[bin]] \"ghost\"") && text(&built).contains("src/bin/ghost.gos"),
        "{}",
        text(&built)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
