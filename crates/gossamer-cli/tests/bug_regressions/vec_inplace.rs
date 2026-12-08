// Regression tests for in-place collection growth in the bytecode VM
// (`gos run --no-jit`) and the default runner. Each test runs a small
// Gossamer program and asserts its output; the run deadline in
// `run_with_timeout` doubles as the performance guard where a fix
// removed a per-call whole-collection copy.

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
/// both print `expected` and exit cleanly. A quadratic run cannot finish
/// inside `PER_RUN_TIMEOUT`, so the deadline is the performance assertion.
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
    // A `push` loop on a `&mut Vec<(f64, f64, f64)>` parameter reached the
    // generic `push` builtin, which rebuilt the whole vector on every call
    // (`copy_with_capacity`), so 400k pushes took minutes instead of
    // milliseconds. The bytecode compiler classified the receiver by its
    // *reference* type (`&mut Vec<T>`), which failed the concrete-Vec test;
    // only the flat scalar-tagged locals (Vec<i64> / Vec<f64> parameters)
    // were still admitted, so aggregate-element vectors fell back to the
    // copying builtin. Peeling the reference restores the in-place
    // `Op::VecPush`, which grows via `Arc::make_mut` in amortized O(1).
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
    // `(*out).push(..)` names the same place `out.push(..)` does, and
    // `compile_method_call` already normalizes it that way. The statement
    // in-place path ran before that normalization, so the explicit-deref
    // form fell through to the copying builtin and stayed quadratic.
    // Normalizing the receiver at the top of the in-place path keeps both
    // spellings on `Op::VecPush`.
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
