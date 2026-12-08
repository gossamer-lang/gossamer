// Regression tests for in-place collection growth in the bytecode VM
// (`gos run --no-jit`) and the default runner. Each test runs a small
// Gossamer program and asserts its output. The run deadline in
// `run_with_timeout` also guards performance: the in-place op keeps
// these loops linear, while a per-call whole-vector copy does not
// finish in time.

fn run_vm_no_jit(src: &Path) -> (String, String, Option<i32>) {
    let child = Command::new(gos_bin())
        .arg("run")
        .arg("--no-jit")
        .arg(src)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos");
    run_with_timeout(child)
}

/// Runs `src` on the default runner and on the bytecode VM, and asserts
/// both print `expected` and exit cleanly. Each loop grows its vector in
/// place, so a per-call whole-vector copy cannot complete inside
/// `PER_RUN_TIMEOUT`; the deadline is the performance assertion.
fn assert_runs_on_both_tiers(src: &str, tag: &str, expected: &str) {
    let dir = fresh_dir(tag);
    let path = write_source(&dir, tag, src);
    let vm = run_vm(&path);
    let bytecode = run_vm_no_jit(&path);
    let _ = std::fs::remove_dir_all(&dir);
    for (tier, run) in [("vm", &vm), ("bytecode", &bytecode)] {
        assert_eq!(run.2, Some(0), "{tier} stderr: {}", run.1);
        assert_eq!(run.0, expected, "{tier} output: {:?}", run.0);
    }
}

#[test]
fn pushing_aggregate_elements_through_a_mut_vec_parameter_is_linear() {
    // `out.push(..)` on a `&mut Vec<T>` parameter compiles to the in-place
    // `Op::VecPush`, which grows the receiver through `Arc::make_mut` in
    // amortized O(1). The compiler peels the `&mut` off the receiver type
    // before the concrete-Vec checks, so aggregate-element vectors such as
    // `Vec<(f64, f64, f64)>` take the same in-place path as flat
    // scalar-tagged locals; 400k pushes complete well inside the deadline.
    let src = r#"
fn fill(n: i64, out: &mut Vec<(f64, f64, f64)>) {
    for i in 0..n {
        out.push((i as f64, 0.0, 0.0))
    }
}

fn main() {
    let n: i64 = 400_000
    let mut v: Vec<(f64, f64, f64)> = #[]
    fill(n, &mut v)
    let mut sum: f64 = 0.0
    for i in 0..v.len() {
        let x, _, _ = v[i]
        sum += x
    }
    let last = v[v.len() - 1]
    println("len={}", v.len())
    println("last_ok={}", last.0 == 399_999.0)
    println("sum_ok={}", sum == 79_999_800_000.0)
}
"#;
    assert_runs_on_both_tiers(
        src,
        "vec_push_mut_param",
        "len=400000\nlast_ok=true\nsum_ok=true\n",
    );
}

#[test]
fn pushing_through_an_explicit_deref_mut_vec_parameter_is_linear() {
    // The explicit-deref spelling `(*out).push(..)` names the same place
    // `out.push(..)` does. The statement in-place path normalizes the
    // receiver first, so both spellings compile to `Op::VecPush` and run
    // in linear time.
    let src = r#"
fn fill(n: i64, out: &mut Vec<(f64, f64, f64)>) {
    for i in 0..n {
        (*out).push((i as f64, 0.0, 0.0))
    }
}

fn main() {
    let n: i64 = 400_000
    let mut v: Vec<(f64, f64, f64)> = #[]
    fill(n, &mut v)
    let last = v[v.len() - 1]
    println("len={}", v.len())
    println("last_ok={}", last.0 == 399_999.0)
}
"#;
    assert_runs_on_both_tiers(
        src,
        "vec_push_deref_param",
        "len=400000\nlast_ok=true\n",
    );
}
