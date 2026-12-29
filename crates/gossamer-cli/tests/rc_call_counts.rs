//! The reference-count traffic in the uniqueness benchmarks' functions is
//! pinned, so a change that reintroduces it fails here rather than in a
//! benchmark someone has to notice.
//!
//! The numbers are counts of call sites in the optimised MIR, not calls made
//! at run time. Changing one is a deliberate act: the commit that does it
//! says which handoff it gained or lost and why.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

/// Retain, release, and deep-copy call sites in the named functions.
#[derive(Debug, Default, PartialEq, Eq)]
struct RcCounts {
    retain: usize,
    release: usize,
    clone: usize,
}

const RETAINS: &[&str] = &[
    "gos_rt_rc_retain",
    "gos_rt_vec_retain",
    "gos_rt_str_retain_typed",
    "gos_rt_str_retain",
];
const RELEASES: &[&str] = &[
    "gos_rt_rc_release",
    "gos_rt_vec_free",
    "gos_rt_str_free_typed",
    "gos_rt_str_free",
];
const CLONES: &[&str] = &["gos_rt_vec_clone", "gos_rt_map_clone", "gos_rt_set_clone"];

/// Builds `benchmark` with the release pipeline and counts the RC call sites
/// in each of `functions` in the MIR the backend receives.
fn rc_call_counts(benchmark: &str, functions: &[&str]) -> BTreeMap<String, RcCounts> {
    let root = workspace_root();
    let out_dir = std::env::temp_dir().join(format!(
        "gos-rc-counts-{}-{}",
        std::process::id(),
        benchmark.replace('/', "_")
    ));
    let _ = std::fs::remove_dir_all(&out_dir);
    let output = Command::new(env!("CARGO_BIN_EXE_gos"))
        .args(["build", "--release", "--out-dir"])
        .arg(&out_dir)
        .arg(root.join(benchmark))
        .env("GOS_LLVM_DUMP_MIR", "1")
        .output()
        .expect("run gos build");
    let _ = std::fs::remove_dir_all(&out_dir);
    assert!(
        output.status.success(),
        "gos build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dump = String::from_utf8_lossy(&output.stderr);
    let mut counts: BTreeMap<String, RcCounts> = BTreeMap::new();
    for (name, blocks) in mir_functions(&dump) {
        if !functions.contains(&name) {
            continue;
        }
        let pads = landing_pad_blocks(&blocks);
        let entry = counts.entry(name.to_string()).or_default();
        for line in blocks
            .iter()
            .enumerate()
            .filter(|(index, _)| !pads.contains(index))
            .flat_map(|(_, lines)| lines.iter())
        {
            let calls = |names: &[&str]| {
                names
                    .iter()
                    .filter(|name| line.contains(&format!("\"{name}\"")))
                    .count()
            };
            entry.retain += calls(RETAINS);
            entry.release += calls(RELEASES);
            entry.clone += calls(CLONES);
        }
    }
    for function in functions {
        assert!(
            counts.contains_key(*function),
            "{benchmark}: no MIR for {function} in the dump"
        );
    }
    counts
}

/// Each function of a MIR dump with its blocks, each block's lines in order.
fn mir_functions(dump: &str) -> Vec<(&str, Vec<Vec<&str>>)> {
    let mut out: Vec<(&str, Vec<Vec<&str>>)> = Vec::new();
    for line in dump.lines() {
        if let Some(name) = line
            .strip_prefix("=== MIR ")
            .and_then(|rest| rest.strip_suffix(" ==="))
        {
            out.push((name, Vec::new()));
            continue;
        }
        let Some((_, blocks)) = out.last_mut() else {
            continue;
        };
        if line.trim_start().starts_with("bb") && line.trim_end().ends_with(':') {
            blocks.push(Vec::new());
        } else if let Some(block) = blocks.last_mut() {
            block.push(line);
        }
    }
    out
}

/// The blocks of a function's landing pads: those reachable from the two pad
/// arms of its unwind probe, which run only when a panic leaves the function.
fn landing_pad_blocks(blocks: &[Vec<&str>]) -> BTreeSet<usize> {
    let targets = |line: &str| -> Vec<usize> {
        line.split("BlockId(")
            .skip(1)
            .filter_map(|rest| rest.split(')').next()?.parse().ok())
            .collect()
    };
    let arms = |line: &str, arm: &str| -> Option<usize> {
        let rest = &line[line.find(&format!("({arm}, BlockId("))? + arm.len() + 11..];
        rest.split(')').next()?.parse().ok()
    };
    let mut stack: Vec<usize> = Vec::new();
    for block in blocks {
        if block
            .iter()
            .any(|line| line.contains("\"gos_unwind_probe\""))
        {
            let terminator = block.last().copied().unwrap_or_default();
            stack.extend(arms(terminator, "1"));
            stack.extend(arms(terminator, "2"));
        }
    }
    let mut pads = BTreeSet::new();
    while let Some(index) = stack.pop() {
        if index >= blocks.len() || !pads.insert(index) {
            continue;
        }
        if let Some(terminator) = blocks[index].last() {
            stack.extend(targets(terminator));
        }
    }
    pads
}

fn expect(benchmark: &str, pinned: &[(&str, RcCounts)]) {
    let functions: Vec<&str> = pinned.iter().map(|(name, _)| *name).collect();
    let counts = rc_call_counts(benchmark, &functions);
    for (function, want) in pinned {
        assert_eq!(
            counts.get(*function),
            Some(want),
            "{benchmark}: RC call sites in {function} drifted"
        );
    }
}

#[test]
fn vector_pipeline_rc_calls_are_pinned() {
    expect(
        "benchmarks/uniqueness/vector_pipeline.gos",
        &[
            (
                "build",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
            (
                "scale",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
            (
                "keep_even",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
            (
                "stage",
                RcCounts {
                    retain: 0,
                    release: 3,
                    clone: 0,
                },
            ),
        ],
    );
}

#[test]
fn aggregate_walk_rc_calls_are_pinned() {
    expect(
        "benchmarks/uniqueness/aggregate_walk.gos",
        &[
            (
                "point",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
            // A temporary moved whole into a local is built in that local,
            // so only the local's releases remain.
            (
                "shape",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
            // The caller holds `s` for the whole call, so the loops over its
            // fields walk them without a count of their own.
            (
                "walk",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
            // A value a loop region builds is given back before the region
            // pops, and a release that only ever sees a null is dropped.
            (
                "main",
                RcCounts {
                    retain: 0,
                    release: 7,
                    clone: 0,
                },
            ),
        ],
    );
}

#[test]
fn string_builder_rc_calls_are_pinned() {
    expect(
        "benchmarks/uniqueness/string_builder.gos",
        &[
            (
                "render",
                RcCounts {
                    retain: 0,
                    release: 1,
                    clone: 0,
                },
            ),
            (
                "page",
                RcCounts {
                    retain: 0,
                    release: 1,
                    clone: 0,
                },
            ),
            (
                "main",
                RcCounts {
                    retain: 0,
                    release: 4,
                    clone: 0,
                },
            ),
        ],
    );
}

/// A parallel adapter's leaf closures run once per chunk of elements. They
/// must take no reference counts of their own, or every element pays for one
/// on the parallel path that the sequential walk does not, and the
/// adapter's result is handed to its binding rather than copied.
#[test]
fn parallel_benchmark_rc_calls_are_pinned() {
    let none = || RcCounts {
        retain: 0,
        release: 0,
        clone: 0,
    };
    expect(
        "benchmarks/parallel/stats.gos",
        &[
            ("value", none()),
            ("__closure_0.main", none()),
            ("__closure_1.main", none()),
            ("__closure_2.main", none()),
            ("__closure_3.main", none()),
            ("__closure_4.main", none()),
            ("__closure_5.main", none()),
        ],
    );
    expect(
        "benchmarks/parallel/mandelbrot.gos",
        &[
            ("escape", none()),
            ("row", none()),
            ("__closure_0.main", none()),
            ("__closure_1.main", none()),
        ],
    );
    let stats = rc_call_counts("benchmarks/parallel/stats.gos", &["main"]);
    let mandelbrot = rc_call_counts("benchmarks/parallel/mandelbrot.gos", &["main"]);
    assert_eq!(
        stats["main"].clone, 0,
        "an adapter's result was copied into its binding"
    );
    assert_eq!(
        mandelbrot["main"].clone, 0,
        "an adapter's result was copied into its binding"
    );
}

#[test]
fn a_parameter_buffer_reaches_std_readers_uncopied() {
    let functions = [
        "main",
        "word_at",
        "wide_at",
        "window_crc",
        "whole_crc",
        "digest",
        "text_at",
        "field_at",
    ];
    let counts = rc_call_counts(
        "feature-testing-examples/std_calls_borrow_param_buffers.gos",
        &functions,
    );
    for function in functions {
        assert_eq!(
            counts[function].clone, 0,
            "{function} copies a buffer a standard-library reader only reads"
        );
    }
}

#[test]
fn struct_field_borrow_rc_calls_are_pinned() {
    expect(
        "benchmarks/uniqueness/struct_field_borrow.gos",
        &[
            (
                "Statement::render",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
            (
                "write_row",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
        ],
    );
}

#[test]
fn a_spawn_shares_captures_nothing_writes_after_it() {
    let functions = ["parallel_sum", "labelled", "written_after_spawn"];
    let counts = rc_call_counts(
        "feature-testing-examples/spawn_shared_captures.gos",
        &functions,
    );
    for function in ["parallel_sum", "labelled"] {
        assert_eq!(
            counts[function].clone, 0,
            "{function} copies a capture no code can change after the spawn"
        );
    }
    assert!(
        counts["written_after_spawn"].clone > 0,
        "a capture the spawning code writes afterwards needs a snapshot"
    );
}

#[test]
fn a_let_neither_side_can_write_shares_its_value() {
    let counts = rc_call_counts(
        "feature-testing-examples/immutable_let_shares.gos",
        &["read_only", "alias"],
    );
    assert_eq!(
        counts["read_only"].clone, 0,
        "read_only copies a value no binding can write"
    );
    // `let b = a` shares; `let mut c = b` and the `mut` parameter `grow`
    // takes each need a value of their own.
    assert_eq!(
        counts["alias"].clone, 2,
        "alias copies only for its `mut` binding and its `mut` parameter"
    );
}

#[test]
fn unwrapped_payload_rc_calls_are_pinned() {
    expect(
        "benchmarks/uniqueness/unwrapped_payload.gos",
        &[
            (
                "unwrap_option",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
            // `Result<Shape, errors::Error>` is held as a tuple whose error
            // field is its one counted value: the `Ok` exit releases that
            // empty field and the `Err` exit moves the error into the result.
            // The temporaries moved into `checked` and the result are built
            // in place and release nothing of their own.
            (
                "unwrap_result",
                RcCounts {
                    retain: 0,
                    release: 1,
                    clone: 0,
                },
            ),
        ],
    );
}

#[test]
fn unit_variants_rc_calls_are_pinned() {
    expect(
        "benchmarks/uniqueness/unit_variants.gos",
        &[
            (
                "from_code",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
            (
                "primaries",
                RcCounts {
                    retain: 0,
                    release: 0,
                    clone: 0,
                },
            ),
        ],
    );
}

/// `csv::read`'s answer read only by index is a table over the document's
/// text; one whose fields are kept is the records themselves.
#[test]
fn csv_read_only_by_index_builds_a_table() {
    let root = workspace_root();
    let out_dir = std::env::temp_dir().join(format!("gos-csv-table-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out_dir);
    let output = Command::new(env!("CARGO_BIN_EXE_gos"))
        .args(["build", "--release", "--out-dir"])
        .arg(&out_dir)
        .arg(root.join("feature-testing-examples/csv_indexed_reads.gos"))
        .env("GOS_LLVM_DUMP_MIR", "1")
        .output()
        .expect("run gos build");
    let _ = std::fs::remove_dir_all(&out_dir);
    assert!(
        output.status.success(),
        "gos build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dump = String::from_utf8_lossy(&output.stderr);
    let functions = mir_functions(&dump);
    let calls = |function: &str, callee: &str| {
        let (_, blocks) = functions
            .iter()
            .find(|(name, _)| *name == function)
            .unwrap_or_else(|| panic!("no MIR for {function} in the dump"));
        blocks
            .iter()
            .flatten()
            .filter(|line| line.contains(&format!("\"{callee}\"")))
            .count()
    };
    for function in ["totals", "points"] {
        assert_eq!(
            calls(function, "gos_rt_csv_table"),
            1,
            "{function} reads a table"
        );
        assert_eq!(
            calls(function, "gos_rt_csv_read"),
            0,
            "{function} builds no records"
        );
    }
    assert_eq!(
        calls("kept", "gos_rt_csv_read"),
        1,
        "kept holds the records"
    );
    assert_eq!(calls("kept", "gos_rt_csv_table"), 0, "kept reads no table");
}
