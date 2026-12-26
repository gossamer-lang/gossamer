//! The runtime sets the allocator's arena options before anything at startup
//! allocates, so an environment variable the runtime reads, such as
//! `GOS_ALLOC_PURGE_DELAY`, leaves the allocator's memory set up the same way.

use std::path::PathBuf;
use std::process::Command;

fn gos_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

const PROGRAM: &str = r#"
fn main() {
    let mut words: Map<String, i64> = {}
    for i in 0..20000 {
        words.inc(f"w{i % 5000}")
    }
    println(words.len())
}
"#;

/// The allocator counters a configuration decides. Windows purges on a timer,
/// so how often it commits memory again depends on timing there.
const COUNTERS: &[&str] = if cfg!(windows) {
    &["mmaps"]
} else {
    &["mmaps", "commits"]
};

/// How many times each configuration runs. The allocator places its arena at
/// a random address and maps one more table for each 512 MiB boundary the
/// heap crosses, so a run can report one mapping more than the configuration
/// needs. The smallest count over the runs is the one it needs.
const RUNS: usize = 6;

/// The program's output, the smallest value of each of the [`COUNTERS`] over
/// [`RUNS`] runs, from the statistics the allocator prints at exit when
/// `MIMALLOC_SHOW_STATS` is set, and the last run's statistics whole, for a
/// failure to show.
fn os_calls(bin: &PathBuf, extra_env: &[(&str, &str)]) -> (String, Vec<u64>, String) {
    let mut smallest = vec![u64::MAX; COUNTERS.len()];
    let mut stdout = String::new();
    let mut stats = String::new();
    for _ in 0..RUNS {
        let mut cmd = Command::new(bin);
        cmd.env("MIMALLOC_SHOW_STATS", "1");
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        let out = cmd.output().expect("run the program");
        assert!(out.status.success(), "{out:?}");
        stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        stats = String::from_utf8_lossy(&out.stderr).into_owned();
        for (name, least) in COUNTERS.iter().zip(&mut smallest) {
            let count = stats
                .lines()
                .find_map(|line| {
                    let value = line.trim().strip_prefix(name)?.trim().strip_prefix(':')?;
                    value.split_whitespace().next()?.parse::<u64>().ok()
                })
                .unwrap_or_else(|| panic!("no `{name}` in the allocator statistics:\n{stats}"));
            *least = (*least).min(count);
        }
    }
    (stdout, smallest, stats)
}

#[test]
fn reading_the_purge_delay_from_the_environment_leaves_the_arenas_unchanged() {
    let dir = std::env::temp_dir().join(format!("gos-alloc-order-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the test folder");
    let source = dir.join("words.gos");
    std::fs::write(&source, PROGRAM).expect("write the program");
    let built = Command::new(gos_bin())
        .args(["build", "--release"])
        .arg(&source)
        .output()
        .expect("run gos build");
    assert!(built.status.success(), "{built:?}");
    let bin = dir
        .join("target")
        .join("release")
        .join(format!("words{}", std::env::consts::EXE_SUFFIX));

    let (plain_out, plain, plain_stats) = os_calls(&bin, &[]);
    // The default delay, so the setting itself changes nothing.
    let (set_out, set, set_stats) = os_calls(&bin, &[("GOS_ALLOC_PURGE_DELAY", "1000")]);
    assert_eq!(plain_out.trim(), "5000");
    assert_eq!(set_out, plain_out);
    assert_eq!(
        set, plain,
        "the variable changed how the allocator maps memory:\n{plain_stats}\n{set_stats}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
