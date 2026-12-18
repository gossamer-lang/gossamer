#[test]
fn format_macro_result_is_typed_as_string() {
    // `format!("{}{}", a, b).len()` returned a multi-trillion
    // garbage value in the cranelift compiled tier because the
    // typechecker had no signature for the parser-emitted
    // `__concat` intrinsic. The result local was typed as
    // `Var(_)` and the `.len()` dispatch picked `gos_rt_len`
    // (the generic Vec/HashMap length helper) instead of
    // `gos_rt_str_len`. The generic helper read a Vec
    // header from the *c_char pointer and printed garbage.
    // Fix: the typechecker now pins `__concat` / `__fmt_prec`
    // / `format` to `String` and `println` / `print` /
    // `eprintln` / `eprint` to `Unit` in its fallback table.
    let src = r#"
fn main() {
    let a = "foo"
    let b = "bar"
    let combined = format("{}{}", a, b)
    println("len = {}", combined.len())
}
"#;
    let dir = fresh_dir("format_len_typed");
    let path = write_source(&dir, "format_len_typed", src);
    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert!(
        run.0.contains("len = 6"),
        "vm: expected len=6, got: {:?}",
        run.0
    );
    let cl_dir = dir.join("cl");
    fs::create_dir_all(&cl_dir).unwrap();
    let bin = build_native(&path, &cl_dir).expect("cranelift build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert!(
        native.0.contains("len = 6"),
        "native: expected len=6, got: {:?}",
        native.0
    );
}

#[test]
fn immutable_static_path_resolves_to_typed_constant() {
    // `static N: i64 = 5; println!("{}", N)` previously
    // segfaulted in the cranelift compiled tier (and emitted
    // empty output). The typechecker left the path expression
    // typed as `Var(_)`, and `consts.get(def)` returned None
    // for static items (only `const` items were folded), so
    // `N` lowered as a `FnRef` whose pointer was then handed
    // to `gos_rt_concat_str` and caused a strlen segfault.
    // Fix: extend `collect_const_values` to fold immutable
    // `static` items too, and pin the local's MIR type from
    // the const value's shape when the typechecker leaves it
    // as `Var(_)` so format-arg dispatch picks the right
    // helper (concat_i64 / concat_f64 / concat_str etc.).
    let src = r#"
static MAX_RETRIES: i64 = 5
static THRESHOLD: f64 = 0.75
static GREETING: String = "hello"

fn above_threshold(v: f64) -> bool {
    v > THRESHOLD
}

fn main() {
    println("MAX_RETRIES = {}", MAX_RETRIES)
    println("THRESHOLD = {}", THRESHOLD)
    println("GREETING = {}", GREETING)
    println("above(0.5) = {}", above_threshold(0.5))
    println("above(0.8) = {}", above_threshold(0.8))
}
"#;
    let dir = fresh_dir("static_items_typed");
    let path = write_source(&dir, "static_items_typed", src);
    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert!(run.0.contains("MAX_RETRIES = 5"), "vm got: {:?}", run.0);
    assert!(run.0.contains("THRESHOLD = 0.75"), "vm got: {:?}", run.0);
    assert!(run.0.contains("GREETING = hello"), "vm got: {:?}", run.0);
    assert!(run.0.contains("above(0.5) = false"), "vm got: {:?}", run.0);
    assert!(run.0.contains("above(0.8) = true"), "vm got: {:?}", run.0);
    let cl_dir = dir.join("cl");
    fs::create_dir_all(&cl_dir).unwrap();
    let bin = build_native(&path, &cl_dir).expect("cranelift build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert!(
        native.0.contains("MAX_RETRIES = 5"),
        "native got: {:?}",
        native.0
    );
    assert!(
        native.0.contains("THRESHOLD = 0.75"),
        "native got: {:?}",
        native.0
    );
    assert!(
        native.0.contains("GREETING = hello"),
        "native got: {:?}",
        native.0
    );
    assert!(
        native.0.contains("above(0.5) = false"),
        "native got: {:?}",
        native.0
    );
    assert!(
        native.0.contains("above(0.8) = true"),
        "native got: {:?}",
        native.0
    );
}

#[test]
fn const_vec_string_contains_reads_the_real_vector_across_tiers() {
    // A top-level `const` whose initializer is heap-typed (`Vec<String>`
    // here) has no `ConstValue` representation, so `consts.get(def)` found
    // nothing and every reference fell through to the `FnRef` fallback -
    // treating the const like a named function and handing its bogus
    // pointer to `gos_rt_vec_contains_str` as the receiver. `contains`
    // silently returned `false` for a value that was present, only in the
    // compiled tiers (the VM resolves globals through a separate path).
    // Fix: a path resolving to such a const now re-lowers its declaration
    // expression at the reference site instead of falling to `FnRef`.
    let src = r#"
const GOOS: Vec<String> = Vec::from(["linux", "darwin"])

fn is_goos(s: String) -> bool {
    GOOS.contains(s)
}

fn check() -> bool {
    let v = Vec::from(["bandwidth", "linux"])
    let last = v[v.len() - 1]
    let found = is_goos(last)
    let mut sum = 0
    for i in 0..v.len() {
        sum = sum + i
    }
    found
}

fn main() {
    println("detected: {}", check())
}
"#;
    let expected = "detected: true\n";
    let dir = fresh_dir("const_vec_string_contains");
    let path = write_source(&dir, "const_vec_string_contains", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    // `check` statically contains a loop, so the in-process JIT eagerly
    // promotes it on its first call without needing `GOS_JIT_ONLY`.
    let jit = Command::new(gos_bin())
        .arg("run")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn jit run");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wrapping_arithmetic_operators_match_across_tiers() {
    let src = r"
fn main() {
    let max: i64 = 9223372036854775807
    println(max +% 1)
    println(max *% 2)
    println(127i8 +% 1i8)
    println(200u8 +% 100u8)
}
";
    let expected = "-9223372036854775808\n-2\n-128\n44\n";
    let dir = fresh_dir("wrapping_arithmetic_operators");
    let path = write_source(&dir, "wrapping_arithmetic_operators", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    let jit = Command::new(gos_bin())
        .arg("run")
        .env("GOS_JIT_ONLY", "main")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn forced JIT");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fixed_u8_array_to_vec_preserves_packed_positions_across_tiers() {
    let src = r"
fn main() {
    let mut bytes = [0u8; 10]
    bytes[1] = 11u8
    bytes[7] = 77u8
    let values: Vec<u8> = bytes.to_vec()
    println(values[1])
    println(values[7])
    println(values.len())
}
";
    let expected = "11\n77\n10\n";
    let dir = fresh_dir("fixed_u8_array_to_vec");
    let path = write_source(&dir, "fixed_u8_array_to_vec", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    let jit = Command::new(gos_bin())
        .arg("run")
        .env("GOS_JIT_ONLY", "main")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn forced JIT");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shared_borrow_of_indexed_string_passes_the_string_value() {
    let src = r"
use std::env
use std::strconv

fn main() {
    let args = env::args()
    println(strconv::parse_i64(args[0]).unwrap_or(9))
}
";
    let dir = fresh_dir("indexed_string_shared_borrow");
    let path = write_source(&dir, "indexed_string_shared_borrow", src);

    let vm = Command::new(gos_bin())
        .arg("run")
        .env("GOS_JIT", "0")
        .arg(&path)
        .arg("123")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn VM");
    let vm = run_with_timeout(vm);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, "123\n");

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = Command::new(bin)
            .arg("123")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn native");
        let native = run_with_timeout(native);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, "123\n");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn static_mut_assignment_does_not_error_at_runtime() {
    // `static mut COUNTER: i64 = 0; COUNTER = 100` previously
    // failed in the VM with "name `COUNTER` is not bound in
    // this scope" because `eval_assign` only consulted the
    // goroutine-local `Env`, not the tree-walker's globals
    // table where statics live. The tree-walker's `eval_path`
    // already resolves the read against globals, so the
    // asymmetry was invisible until a write hit. This test
    // pins the no-error contract; it does *not* yet assert
    // that the read sees the written value, because the
    // bytecode VM's globals are a separate `Arc<HashMap>` and
    // sharing storage with the tree-walker is an open
    // follow-up. The contract today: writes accept, reads
    // return the initial value (consistent with cranelift on
    // this build).
    let src = r#"
static mut N: i64 = 7

fn main() {
    unsafe { println("start = {}", N) }
    unsafe { N = 42 }
    unsafe { println("after = {}", N) }
}
"#;
    let dir = fresh_dir("static_mut_assign");
    let path = write_source(&dir, "static_mut_assign", src);
    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert!(
        run.0.contains("start = 7"),
        "vm: expected static-mut initial value visible, got: {:?}",
        run.0,
    );
    assert!(
        run.0.contains("after ="),
        "vm: expected the post-assign println to run instead of erroring, got: {:?}",
        run.0,
    );
    let cl_dir = dir.join("cl");
    fs::create_dir_all(&cl_dir).unwrap();
    let bin = build_native(&path, &cl_dir).expect("cranelift build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert!(
        native.0.contains("start = 7"),
        "native: expected static-mut initial value visible, got: {:?}",
        native.0,
    );
    assert!(
        native.0.contains("after ="),
        "native: expected the post-assign println to run instead of erroring, got: {:?}",
        native.0,
    );
}

#[test]
fn at_binding_subpattern_actually_filters_match_arms() {
    // `x @ literal` and `x @ lo..=hi` previously dropped the
    // subpattern at the AST→HIR boundary: `lower_pat_kind`
    // destructured `AstPatKind::Ident { name, mutability, .. }`
    // with `..` swallowing the `subpattern` field. Both VM and
    // cranelift always picked the first arm with a stale binding;
    // cranelift additionally bound `x` to a heap pointer instead
    // of the integer value (a representation-drift symptom).
    // The fix introduces `HirPatKind::At { name, mutable, sub }`
    // and threads it through every consumer (HIR walker, MIR
    // match lowering, exhaustiveness check, tree-walker
    // pattern matchers).
    let src = r#"
fn classify(n: i64) -> String {
    match n {
        x @ 0 => format("zero ({})", x),
        x @ 1..=3 => format("small {}", x),
        x @ 4..=10 => format("medium {}", x),
        x => format("other {}", x),
    }
}

fn main() {
    let inputs = [0, 1, 2, 3, 4, 7, 10, 11, -1]
    for n in inputs {
        println("{}", classify(n))
    }
}
"#;
    let dir = fresh_dir("at_binding_filter");
    let path = write_source(&dir, "at_binding_filter", src);
    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    let expected =
        "zero (0)\nsmall 1\nsmall 2\nsmall 3\nmedium 4\nmedium 7\nmedium 10\nother 11\nother -1\n";
    assert_eq!(
        run.0, expected,
        "vm: at-binding subpattern; got: {:?}",
        run.0
    );
    let cl_dir = dir.join("cl");
    fs::create_dir_all(&cl_dir).unwrap();
    let bin = build_native(&path, &cl_dir).expect("cranelift build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert_eq!(
        native.0, expected,
        "native: at-binding subpattern; got: {:?}",
        native.0
    );
}

#[test]
fn continue_in_for_vec_iter_advances_index() {
    // `for x in xs.iter() { if cond { continue } body }`
    // previously livelocked the bytecode VM for the same reason
    // as the for-range case: the vec-iter fast path's `continue`
    // skipped the index increment that lives between the body
    // and the back-edge.
    let src = r#"
fn main() {
    let xs: Vec<i64> = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10].to_vec()
    let mut acc: i64 = 0
    for x in xs.iter() {
        if x % 3 == 0 {
            continue
        }
        acc = acc + x
    }
    println("acc={}", acc)
}
"#;
    let dir = fresh_dir("continue_for_vec_iter");
    let path = write_source(&dir, "continue_for_vec_iter", src);
    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert!(
        run.0.contains("acc=37"),
        "vm: expected acc=37, got: {:?}",
        run.0
    );
    let cl_dir = dir.join("cl");
    fs::create_dir_all(&cl_dir).unwrap();
    let bin = build_native(&path, &cl_dir).expect("cranelift build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert!(
        native.0.contains("acc=37"),
        "native: expected acc=37, got: {:?}",
        native.0
    );
}

#[test]
fn result_option_payload_literal_matches_correct_arm() {
    // `Ok(1)` / `Ok(2)` must route to different arms in both VM and compiled.
    let src = r#"
fn classify(r: Result<i64, i64>) -> String {
    match r {
        Ok(1) => "one",
        Ok(2) => "two",
        Ok(_) => "other-ok",
        Err(_) => "err",
    }
}

fn pick(o: Option<i64>) -> String {
    match o {
        Some(10) => "ten",
        Some(20) => "twenty",
        None => "none",
        _ => "other",
    }
}

fn main() {
    println("{}", classify(Ok(1)))
    println("{}", classify(Ok(2)))
    println("{}", classify(Ok(99)))
    println("{}", classify(Err(0)))
    println("{}", pick(Some(10)))
    println("{}", pick(Some(20)))
    println("{}", pick(None))
}
"#;
    let expected = "one\ntwo\nother-ok\nerr\nten\ntwenty\nnone\n";
    let dir = fresh_dir("payload_literal_match");
    let path = write_source(&dir, "payload_literal_match", src);
    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert_eq!(run.0, expected, "vm: got {:?}", run.0);
    let cl_dir = dir.join("cl");
    fs::create_dir_all(&cl_dir).unwrap();
    let bin = build_native(&path, &cl_dir).expect("cranelift build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert_eq!(native.0, expected, "native: got {:?}", native.0);
}

#[test]
fn unary_prefix_at_line_start_breaks_statement() {
    // `&mut lines`, `*p`, `-n` at the start of a line after a
    // semicolonless statement must parse as a new statement, not
    // as a binary continuation of the prior expression.
    let src = r#"
use std::iter

fn push_line(lines: &mut Vec<String>) { lines.push("beta") }

fn main() {
    let mut lines = #["alpha"]
    &mut lines |> push_line
    iter::for_each(lines, |l| println("{}", l))

    let n = 5
    -n
    println("post-neg")

    let mut v = 42
    let p = &mut v
    *p
    println("post-deref={}", *p)
}
"#;
    let expected = "alpha\nbeta\npost-neg\npost-deref=42\n";
    let dir = fresh_dir("unary_line_start");
    let path = write_source(&dir, "unary_line_start", src);
    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert_eq!(run.0, expected, "vm: got {:?}", run.0);
    let bin = build_native(&path, &dir).expect("native build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.0, expected, "native: got {:?}", native.0);
}

#[test]
fn try_operator_in_macro_arg_propagates_early_return() {
    // `?` inside a macro argument - e.g. `print!("{}", expr?)` -
    // must propagate the early-return from the enclosing function,
    // not silently pass the `Err(...)` value through to the macro.
    // The bug: eval_expr_to_value was converting Flow::Return(v)
    // to Ok(v), so the Err value was passed to __concat / print
    // instead of returning early from `cat`.
    let src = r#"
use std::{errors, fs}

fn cat(f: String) -> Result<(), errors::Error> {
    Ok(print("{}", fs::read_to_string(f)?))
}

fn main() {
    if let Err(e) = cat("/nonexistent-regression") {
        println("caught: {e}")
    }
}
"#;
    let expected = "caught: not found: /nonexistent-regression\n";
    let dir = fresh_dir("try_in_macro_arg");
    let path = write_source(&dir, "try_in_macro_arg", src);
    let run = run_vm(&path);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert_eq!(run.0, expected, "vm: got {:?}", run.0);
}

#[test]
fn llvm_named_fn_passed_to_sort_by_emits_typed_store() {
    // `Operand::FnRef` in the LLVM lowerer used to always emit
    // `ptrtoint ptr @"name" to i64`, but the destination slot is
    // ptr-typed when `FnDef → ptr` (e.g. when a named fn is passed
    // as a `Fn(i64,i64)->i64` arg to `sort_by`). The emitted
    // `store ptr %i64_value, ptr %slot` then fails opt validation
    // and the whole module silently falls back to Cranelift.
    let src = r#"
fn cmp(a: i64, b: i64) -> i64 { a - b }
fn main() {
    let mut xs = [5, 2, 4, 1, 3].to_vec()
    xs.sort_by(cmp)
    for x in xs.iter() { println("{}", x) }
}
"#;
    let dir = fresh_dir("llvm_sortby_named_fn");
    let path = write_source(&dir, "llvm_sortby_named_fn", src);
    let scratch = dir.join("rel");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native_release(&path, &scratch).expect("llvm release build");
    let out = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(out.2, Some(0), "native: stderr: {}", out.1);
    assert_eq!(out.0, "1\n2\n3\n4\n5\n");
}

#[test]
fn llvm_vec_of_tuples_index_returns_both_fields() {
    // `Vec<(i64, f64)>`-style tuple element types used to leave
    // the operand of `xs.push((1, 1.5))` typed as
    // `(Var, Var)` in MIR. The LLVM lowerer's `slot_count` for
    // a tuple with `Var` elements returned `None`, the alloca
    // shrank to 1 slot, the second-slot store overflowed, and
    // the subsequent `gos_rt_vec_get_ptr → memcpy` round-trip
    // surfaced garbage in the f64 field.
    let src = r#"
fn main() {
    let mut xs: Vec<(i64, f64)> = [].to_vec()
    xs.push((1, 1.5))
    xs.push((2, 2.5))
    let i: i64 = 1
    let p = xs[i]
    println("{} {}", p.0, p.1)
}
"#;
    let dir = fresh_dir("llvm_vec_tuple_index");
    let path = write_source(&dir, "llvm_vec_tuple_index", src);
    let scratch = dir.join("rel");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native_release(&path, &scratch).expect("llvm release build");
    let out = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(out.2, Some(0), "native: stderr: {}", out.1);
    assert_eq!(out.0, "2 2.5\n");
}

#[test]
fn llvm_tuple_return_array_then_scalar_preserves_both() {
    // Returning an `([f64; N], f64)` tuple used to corrupt every
    // slot past the first: the temporary tuple local was typed
    // `([Var; 4], Var)`, `slot_count` collapsed to `None`, and
    // the alloca undersized to 1 slot. The aggregate-store then
    // overflowed and the subsequent memcpy into the return slot
    // copied stack garbage.
    let src = r#"
fn make() -> ([f64; 4], f64) {
    ([1.5, 2.5, 3.5, 4.5], 99.0)
}
fn main() {
    let pair = make()
    println("{} {} {} {} | {}", pair.0[0], pair.0[1], pair.0[2], pair.0[3], pair.1)
}
"#;
    let dir = fresh_dir("llvm_tuple_arr_scalar");
    let path = write_source(&dir, "llvm_tuple_arr_scalar", src);
    let scratch = dir.join("rel");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native_release(&path, &scratch).expect("llvm release build");
    let out = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(out.2, Some(0), "native: stderr: {}", out.1);
    assert_eq!(out.0, "1.5 2.5 3.5 4.5 | 99\n");
}

#[test]
fn llvm_projected_destinations_accept_calls_aggregates_and_collection_literals() {
    let src = r#"
use std::collections::{Map, Set, BTreeSet}

struct Inner {
    xs: [i64; 2],
    name: String,
}

struct Boxy {
    inner: Inner,
    map: Map<String, i64>,
    set: Set<i64>,
    tree: BTreeSet<i64>,
}

fn make_name(n: i64) -> String {
    format("n={}", n)
}

fn make_pair(a: i64) -> [i64; 2] {
    #[a, a + 1]
}

fn main() {
    let mut b = Boxy {
        inner: Inner { xs: #[0, 0], name: "" },
        map: {},
        set: #{},
        tree: BTreeSet::new(),
    }
    b.inner.name = make_name(7)
    b.inner.xs = make_pair(3)
    b.inner.xs[1] = 9
    b.map.insert("a", b.inner.xs[0])
    b.set.insert(b.inner.xs[1])
    b.tree.insert(4)
    println("{} {} {} {}", b.inner.name, b.map.get("a").unwrap(), b.set.contains(9), b.tree.contains(4))
}
"#;
    let expected = "n=7 3 true true\n";
    let dir = fresh_dir("llvm_projected_dest_literals");
    let path = write_source(&dir, "llvm_projected_dest_literals", src);
    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);
    let scratch = dir.join("rel");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native_release(&path, &scratch).expect("llvm release build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert_eq!(native.0, expected);
}

#[test]
fn native_vec_swap_and_pop_preserve_multiword_elements() {
    let src = r#"
fn main() {
    let mut xs = #[(1, 2), (3, 4)]
    let _ = xs.swap(0, 1)
    match xs.pop() {
        Some(v) => println("{} {}", v.0, v.1),
        None => println("none"),
    }
}
"#;
    let expected = "1 2\n";
    let dir = fresh_dir("native_vec_swap_pop_multiword");
    let path = write_source(&dir, "native_vec_swap_pop_multiword", src);
    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);
    let scratch = dir.join("native");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native(&path, &scratch).expect("native build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert_eq!(native.0, expected);
}

#[test]
fn llvm_tuple_return_from_nested_loop_keeps_second_slot() {
    // `return (a, b)` from inside a nested loop used to drop the
    // second slot - the temporary `(Var, Var)` tuple's alloca
    // sized to one slot, so the aggregate-store overflowed and
    // the memcpy into the return slot only carried 8 valid bytes.
    // fannkuch-shaped programs lost the checksum value (always 0).
    let src = r#"
fn fannkuch(_n: i64) -> (i64, i64) {
    let mut perm = [0, 1, 2, 3, 4]
    let mut max_flips = 0
    let mut checksum = 0
    let mut sign = true
    let mut nperm = 0
    loop {
        let mut flips = 0
        let mut k = perm[0]
        while k != 0 {
            let mut i = 0
            let mut j = k
            while i < j {
                let t = perm[i]
                perm[i] = perm[j]
                perm[j] = t
                i += 1
                j -= 1
            }
            k = perm[0]
            flips += 1
        }
        if flips > max_flips { max_flips = flips }
        checksum += if sign { flips } else { -flips }
        if nperm >= 30 {
            return (max_flips, checksum)
        }
        nperm += 1
        if sign {
            let t = perm[0]
            perm[0] = perm[1]
            perm[1] = t
            sign = false
        } else {
            let t = perm[1]
            perm[1] = perm[2]
            perm[2] = t
            sign = true
        }
    }
}
fn main() {
    let r = fannkuch(5)
    println("max={} checksum={}", r.0, r.1)
}
"#;
    let dir = fresh_dir("llvm_nested_loop_tuple_ret");
    let path = write_source(&dir, "llvm_nested_loop_tuple_ret", src);
    let scratch = dir.join("rel");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native_release(&path, &scratch).expect("llvm release build");
    let out = run_native(&bin);
    let vm = run_vm(&path);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(out.2, Some(0), "native: stderr: {}", out.1);
    assert_eq!(out.0, vm.0, "native diverged from VM");
    // The exact value can't be 0 - that's the bug shape we're
    // guarding against.
    assert!(!out.0.contains("checksum=0\n"), "second slot dropped");
}

#[test]
fn json_render_adt_text_branch_does_not_free_uninit_pairs_vec() {
    // json::encode(&adt) builds a temporary GosVec (pairs_vec) inside
    // lower_json_render_adt.  The insert_drops_at_returns pass used to
    // emit a gos_rt_vec_free for pairs_vec at every Return block -
    // including the text-mode arm where pairs_vec was never initialised.
    // That produced gos_rt_vec_free(stack_garbage) → segfault in
    // __GI___libc_free.  The fix: emit the free immediately in the JSON
    // arm and re-assign pairs_vec to 0 so the global drop pass skips it.
    let src = r#"
use std::encoding::json

struct Info { num: i64, label: String }

fn show(item: Info, as_json: bool) {
    if as_json {
        println("{}", json::encode(item).unwrap())
    } else {
        println("num={} label={}", item.num, item.label)
    }
}

fn main() {
    let it = Info { num: 42, label: "hello" }
    show(it, false)
}
"#;
    let dir = fresh_dir("json_render_text_branch");
    let path = write_source(&dir, "json_render_text_branch", src);
    let scratch = dir.join("bin");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native(&path, &scratch).expect("build");
    let out = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(out.2, Some(0), "segfault in text branch; stderr: {}", out.1);
    assert_eq!(out.0, "num=42 label=hello\n");
}

#[test]
fn jit_pre_interns_array_index_label_string() {
    // Regression: a program that hits the bounds-check helper
    // path (any `arr[i]` with i64 index) would route through the
    // codegen helper that interns "array index" as the diagnostic
    // label. The pre-pass that pre-interns strings before the
    // parallel codegen phase missed this literal, so the first
    // bounds-checked array access in any body panicked with
    // `OfflineModule: declare_data called in parallel phase`.
    //
    // The fix: pre-intern "array index" alongside `""`, `" "`,
    // and `"<value>"` in the codegen prelude. spectral-norm's
    // `src[j]` access is the canonical trigger.
    let src = "fn main() {\n\
                   let xs: [i64; 4] = [1, 2, 3, 4]\n\
                   let mut sum: i64 = 0\n\
                   let n: i64 = 4\n\
                   let mut i: i64 = 0\n\
                   while i < n {\n\
                       sum += xs[i]\n\
                       i += 1\n\
                   }\n\
                   println(\"{}\", sum)\n\
               }\n";
    let dir = fresh_dir("jit_array_index_pre_intern");
    let path = write_source(&dir, "jit_array_index_pre_intern", src);
    let run = run_vm(&path);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        run.2,
        Some(0),
        "vm: expected clean exit, got {:?}; stderr: {}",
        run.2,
        run.1,
    );
    assert!(
        !run.1.contains("declare_data called in parallel phase"),
        "vm: regressed parallel-phase declare_data panic; stderr: {}",
        run.1
    );
    assert_eq!(run.0.trim_end(), "10");
}

#[test]
fn local_var_shadowing_module_does_not_capture_qualified_path() {
    // Regression: a local binding whose name matches an imported
    // module silently captured every `mod_name::item(...)` call
    // through the VM-tier's tree-walker fallback. `eval_path`
    // looked up the head segment in the env first, returning the
    // local's value (a String), and `apply()` of a non-callable
    // degraded to Unit. The LLVM AOT tier resolved correctly; the
    // VM tier did not - a parity gap that broke askq's
    // `provider::provider_endpoint_and_auth(&cfg, &provider)` call
    // (the local `provider: String` captured the call).
    //
    // The fix: multi-segment paths bypass the env-first lookup.
    // A path's head can only resolve to a module / type / trait -
    // never a local binding.
    let dir = fresh_dir("local_shadow_mod_path");
    fs::write(
        dir.join("project.toml"),
        "[project]\nid = \"example.com/shadow\"\nversion = \"0.0.1\"\n",
    )
    .expect("write project.toml");
    let src_dir = dir.join("src");
    fs::create_dir_all(&src_dir).expect("mk src dir");
    fs::write(
        src_dir.join("main.gos"),
        "mod prov;\n\
         fn main() {\n\
             let prov = \"local-string\"\n\
             let s = prov::greet(prov)\n\
             println(\"{}\", s)\n\
         }\n",
    )
    .expect("write main.gos");
    fs::write(
        src_dir.join("prov.gos"),
        "pub fn greet(who: String) -> String {\n\
             format(\"hello, {}\", who)\n\
         }\n",
    )
    .expect("write prov.gos");
    let main_path = src_dir.join("main.gos");
    let run = run_vm(&main_path);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        run.2,
        Some(0),
        "vm: expected clean exit, got {:?}; stderr: {}",
        run.2,
        run.1
    );
    assert_eq!(
        run.0.trim_end(),
        "hello, local-string",
        "vm: expected greet to run, got stdout: {:?}",
        run.0,
    );
}

#[test]
fn aggregate_alloc_loop_reclaims_deterministically() {
    // Stress: a tight loop that allocates a heap aggregate every
    // iteration and discards it. The MIR drop pass must emit a
    // matching `gos_rt_aggr_free` per iteration. The test verifies:
    //   - the loop produces the correct numeric result (the drop
    //     pass does not free values still held in locals);
    //   - the process exits with status 0 (no segfault, no
    //     double-free in the drop pass);
    //   - all three tiers agree.
    let src = "struct Pair { a: i64, b: i64 }\n\
               fn make(i: i64) -> Pair { Pair { a: i, b: i * 2 } }\n\
               fn main() {\n\
                   let mut total: i64 = 0\n\
                   let mut i: i64 = 0\n\
                   while i < 10000 {\n\
                       let p = make(i)\n\
                       total += p.a + p.b\n\
                       i += 1\n\
                   }\n\
                   println(\"{}\", total)\n\
               }\n";
    let expected = (0i64..10000).map(|i| i + i * 2).sum::<i64>();
    let dir = fresh_dir("tracing_gc_loop");
    let path = write_source(&dir, "tracing_gc_loop", src);

    // VM tier
    let run = {
        let child = Command::new(gos_bin())
            .arg("run")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn gos");
        run_with_timeout(child)
    };
    assert_eq!(
        run.2,
        Some(0),
        "vm: expected clean exit, got {:?}; stderr: {}",
        run.2,
        run.1
    );
    assert_eq!(run.0.trim_end(), expected.to_string(), "vm output mismatch");

    // Debug LLVM tier
    let scratch = dir.join("bin");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native(&path, &scratch).expect("build debug");
    let out = {
        let child = Command::new(&bin)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn debug binary");
        run_with_timeout(child)
    };
    assert_eq!(
        out.2,
        Some(0),
        "debug: expected clean exit, got {:?}; stderr: {}",
        out.2,
        out.1
    );
    assert_eq!(
        out.0.trim_end(),
        expected.to_string(),
        "debug output mismatch"
    );

    // Release LLVM tier
    let bin = build_native_release(&path, &scratch).expect("build release");
    let out = {
        let child = Command::new(&bin)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn release binary");
        run_with_timeout(child)
    };
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        out.2,
        Some(0),
        "release: expected clean exit, got {:?}; stderr: {}",
        out.2,
        out.1
    );
    assert_eq!(
        out.0.trim_end(),
        expected.to_string(),
        "release output mismatch"
    );
}

#[test]
fn named_struct_constructor_is_available_on_vm_and_native_tiers() {
    let src = r#"
struct Pair { left: i64, right: i64 }

fn sum(p: Pair) -> i64 {
    p.left + p.right
}

fn main() {
    let p = Pair { left: 20i64, right: 22i64 }
    println("{}", sum(p))
}
"#;
    let dir = fresh_dir("named_struct_ctor");
    let path = write_source(&dir, "named_struct_ctor", src);

    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert_eq!(run.0.trim_end(), "42", "vm output mismatch");

    let debug_dir = dir.join("debug");
    fs::create_dir_all(&debug_dir).unwrap();
    let debug_bin = build_native(&path, &debug_dir).expect("debug build");
    let debug = run_native(&debug_bin);
    assert_eq!(debug.2, Some(0), "debug stderr: {}", debug.1);
    assert_eq!(debug.0.trim_end(), "42", "debug output mismatch");

    let release_dir = dir.join("release");
    fs::create_dir_all(&release_dir).unwrap();
    let release_bin = build_native_release(&path, &release_dir).expect("release build");
    let release = run_native(&release_bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(release.2, Some(0), "release stderr: {}", release.1);
    assert_eq!(release.0.trim_end(), "42", "release output mismatch");
}

#[test]
fn collection_display_literals_match_vm_and_native_tiers() {
    let src = r#"
use std::collections::BTreeSet

#[derive(Debug)]
struct Rec { name: String, nums: Vec<i64> }

fn main() {
    println("{}", (1, "x", true))
    let mut m = {"a": 1, "b": 2}
    println("{}", (m, #[1, 2, 3]))
    println("{}", #{3, 1, 2})
    println("{}", BTreeSet::from([3, 1, 2]))
    println("{:?}", Rec { name: "r", nums: #[1, 2] })
}
"#;
    let expected = "\
(1, \"x\", true)
({\"a\": 1, \"b\": 2}, #[1, 2, 3])
#{1, 2, 3}
#{1, 2, 3}
Rec { name: \"r\", nums: #[1, 2] }
";
    let dir = fresh_dir("collection_display_literals");
    let path = write_source(&dir, "collection_display_literals", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected, "vm output mismatch");

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected, "native output mismatch");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn aggregate_return_chain_outlives_callee_frame() {
    // Stresses the aggregate-return heap-copy discipline: every
    // iteration calls a function that builds an aggregate on the
    // callee's frame; codegen copies it to the heap at return so
    // the pointer outlives the popped frame, and the caller uses
    // both fields of the returned tuple. The just-returned
    // aggregate must stay intact until the caller consumes it.
    let src = "fn pair_of(i: i64) -> (i64, i64) {\n\
                   (i, i * 7)\n\
               }\n\
               fn main() {\n\
                   let mut sum: i64 = 0\n\
                   let mut i: i64 = 0\n\
                   while i < 5000 {\n\
                       let p = pair_of(i)\n\
                       sum += p.0 + p.1\n\
                       i += 1\n\
                   }\n\
                   println(\"{}\", sum)\n\
               }\n";
    let expected = (0i64..5000).map(|i| i + i * 7).sum::<i64>();
    let dir = fresh_dir("tracing_gc_return_chain");
    let path = write_source(&dir, "tracing_gc_return_chain", src);

    let run = {
        let child = Command::new(gos_bin())
            .arg("run")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn gos");
        run_with_timeout(child)
    };
    assert_eq!(
        run.2,
        Some(0),
        "vm: expected clean exit, got {:?}; stderr: {}",
        run.2,
        run.1
    );
    assert_eq!(
        run.0.trim_end(),
        expected.to_string(),
        "vm aggregate-return chain mismatch (rooted-return discipline broken?)"
    );

    let scratch = dir.join("bin");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native_release(&path, &scratch).expect("build release");
    let out = {
        let child = Command::new(&bin)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn release binary");
        run_with_timeout(child)
    };
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        out.2,
        Some(0),
        "release: expected clean exit, got {:?}; stderr: {}",
        out.2,
        out.1
    );
    assert_eq!(
        out.0.trim_end(),
        expected.to_string(),
        "release aggregate-return chain mismatch"
    );
}

#[test]
fn a_ref_self_method_on_a_primitive_receives_an_address() {
    // A `&self` impl on a primitive read its receiver as an address while the
    // call site passed the value, so `*self` dereferenced the value itself.
    // The receiver is borrowed now, from a local, an element, a loop binding,
    // and a type parameter that resolved to a primitive alike; `&mut self`
    // writes back through that borrow.
    let src = r#"
trait Doubler { fn twice(&self) -> i64 }
impl Doubler for i64 { fn twice(&self) -> i64 { *self * 2 } }

trait Bump { fn bump(&mut self) }
impl Bump for i64 { fn bump(&mut self) { *self += 1 } }

trait Area { fn area(&self) -> i64 }
struct Square { side: i64 }
impl Area for Square { fn area(&self) -> i64 { self.side * self.side } }

fn sum_twice<T: Doubler>(items: Vec<T>) -> i64 {
    let mut total = 0
    for item in items { total += item.twice() }
    total
}

fn first_area<T: Area>(items: Vec<T>) -> i64 { items[0].area() }

fn main() {
    let x = 5
    let xs = #[7, 8]
    let mut m = 1
    m.bump()
    let mut loop_total = 0
    for v in xs { loop_total += v.twice() }
    println("local {}", x.twice())
    println("element {}", xs[0].twice())
    println("loop {}", loop_total)
    println("mut {}", m)
    println("generic-scalar {}", sum_twice(#[1, 2, 3]))
    println("generic-aggregate {}", first_area(#[Square { side: 4 }]))
}
"#;
    let dir = fresh_dir("ref_self_primitive");
    let path = write_source(&dir, "ref_self_primitive", src);
    let expected = [
        "local 10",
        "element 14",
        "loop 30",
        "mut 2",
        "generic-scalar 12",
        "generic-aggregate 16",
    ];
    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    for line in expected {
        assert!(run.0.contains(line), "vm: missing `{line}` in {:?}", run.0);
    }
    let cl_dir = dir.join("cl");
    fs::create_dir_all(&cl_dir).unwrap();
    let bin = build_native(&path, &cl_dir).expect("native build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    for line in expected {
        assert!(
            native.0.contains(line),
            "native: missing `{line}` in {:?}",
            native.0
        );
    }
}

/// Goroutines stranded on several channels must not hold the process at
/// exit. The root cohort reports what it abandons and the pool drain shares
/// its deadline, so the run ends on both tiers instead of waiting forever.
///
/// The spawns are `main`'s own: it is the one function whose children may
/// attach to the root cohort, everywhere else `GT0086` requires a block.
/// Each goroutine waits to receive on a channel whose only sender it holds
/// itself.
#[test]
fn stranded_goroutines_on_several_channels_still_exit() {
    let src = r#"
use std::sync::channel

fn wait_on_itself() {
    let tx, rx = channel::<i64>()
    let got = rx.recv()
    tx.send(0)
}

fn main() {
    for r in 1..=3 {
        for i in 0..2 {
            spawn(|| wait_on_itself(), reason: "w")
        }
        println("round {r}")
    }
    println("main done")
}
"#;
    let dir = fresh_dir("stranded_channels_exit");
    let path = write_source(&dir, "stranded_channels_exit", src);

    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm did not exit: stderr={}", run.1);
    assert!(run.0.contains("main done"), "vm stdout: {:?}", run.0);
    assert!(
        run.1.contains("can never finish"),
        "the drain must name what it left blocked: {:?}",
        run.1
    );

    let native_dir = dir.join("native");
    fs::create_dir_all(&native_dir).unwrap();
    let bin = build_native(&path, &native_dir).expect("native build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        native.2,
        Some(0),
        "native did not exit: stderr={}",
        native.1
    );
    assert!(
        native.1.contains("can never finish"),
        "native drain report: {:?}",
        native.1
    );
}

/// A goroutine profile taken while children are running names them on
/// both tiers, rather than answering the format header alone.
#[test]
fn goroutine_profile_names_live_goroutines() {
    let src = r#"
use std::pprof
use std::time

fn main() {
    let _ = cohort {
        for i in 0..3 {
            spawn(|| { time::sleep(400) }, reason: "sleeper")
        }
        time::sleep(120)
        let p = pprof::goroutine_profile()
        println("{p}")
    }
    println("done")
}
"#;
    let dir = fresh_dir("goroutine_profile_live");
    let path = write_source(&dir, "goroutine_profile_live", src);

    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert_eq!(
        run.0.matches("samples=1").count(),
        3,
        "vm profile must carry one sample per live goroutine: {:?}",
        run.0
    );

    let native_dir = dir.join("native");
    fs::create_dir_all(&native_dir).unwrap();
    let bin = build_native(&path, &native_dir).expect("native build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert_eq!(
        native.0.matches("samples=1").count(),
        3,
        "native profile: {:?}",
        native.0
    );
    // Both tiers name a closure's frame `{closure}`.
    for out in [&run.0, &native.0] {
        assert_eq!(out.matches("{closure}").count(), 3, "{out:?}");
    }
}

/// An `errors::Error` shows its message through a `Result` whose `Ok` type
/// holds a user struct, which routes the operand through the walk that
/// renders types supplying their own rendering.
#[test]
fn error_displays_its_message_through_a_struct_carrying_result() {
    let src = r#"
use std::errors
struct S { value: i64 }

fn direct() -> Result<Vec<S>, errors::Error> { Err(errors::new("boom")) }

fn wrapped() -> Result<S, errors::Error> {
    Err(errors::wrap(errors::new("root"), "outer"))
}

fn main() {
    let a = direct()
    let b = wrapped()
    println("display {a:?}")
    println("debug {a:?}")
    println("chain {b:?}")
}
"#;
    let dir = fresh_dir("error_display_struct_result");
    let path = write_source(&dir, "error_display_struct_result", src);
    let expected = [
        "display Err(boom)",
        "debug Err(boom)",
        "chain Err(outer: root)",
    ];

    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    for line in expected {
        assert!(run.0.contains(line), "vm: missing `{line}` in {:?}", run.0);
    }

    let native_dir = dir.join("native");
    fs::create_dir_all(&native_dir).unwrap();
    let bin = build_native(&path, &native_dir).expect("native build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    for line in expected {
        assert!(
            native.0.contains(line),
            "native: missing `{line}` in {:?}",
            native.0
        );
    }
}

/// A struct read out of a `Map` and handed back through `Ok(..)` keeps its
/// container fields alive for the caller, so the entry the map still holds
/// stays readable on every later lookup.
///
/// The payload wrap's field retains are keyed on the payload's type, not on
/// any local the drop pass owns, so a body owning nothing else still needs
/// them. Reading the map a second time is what makes a missing retain visible:
/// the first read's release frees the entry's own `Vec`, and its length then
/// reads as whatever the allocator handed out next.
#[test]
fn a_map_entry_survives_being_handed_back_through_a_result() {
    let src = r#"
struct Def { name: String, cols: Vec<String> }
struct Eng { tables: Map<String, Def> }

fn get_def(eng: Eng, table: String) -> Result<Def, String> {
    match eng.tables.get(table) {
        Some(d) => return Ok(d),
        None => return Err("no such table: " + table),
    }
}

fn probe(eng: &mut Eng, table: String) -> i64 {
    match get_def(*eng, table) {
        Ok(d) => d.cols.len(),
        Err(_) => -1,
    }
}

fn create(eng: &mut Eng, name: String, cols: Vec<String>) {
    let mut def = Def { name: name, cols: #[] }
    for col in cols {
        def.cols.push(col)
    }
    eng.tables.insert(name, def)
}

fn main() {
    let mut eng = Eng { tables: Map::new() }
    create(&mut eng, "users", #["username", "email", "password", "role", "created_at"])
    println("{} {} {}", probe(&mut eng, "users"), probe(&mut eng, "users"), probe(&mut eng, "users"))
}
"#;
    let dir = fresh_dir("map_entry_through_result");
    let path = write_source(&dir, "map_entry_through_result", src);
    let expected = "5 5 5";

    let run = run_vm(&path);
    assert_eq!(run.2, Some(0), "vm stderr: {}", run.1);
    assert!(run.0.contains(expected), "vm: {:?}", run.0);

    let native_dir = dir.join("native");
    fs::create_dir_all(&native_dir).unwrap();
    let bin = build_native(&path, &native_dir).expect("native build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert!(native.0.contains(expected), "native: {:?}", native.0);
}

/// A `Vec` element aggregate carrying a `Map` field keeps one table per
/// holder across every copy the vec takes: the array-to-Vec conversion, the
/// struct field the vec lands in, and the promoted body that reads the
/// element's table in a loop.
#[test]
fn vec_of_map_field_structs_survives_copies_across_tiers() {
    let src = r"
struct Cell {
    m: Map<i64, i64>
}

struct Network {
    computers: Vec<Cell>
}

fn from_array() -> i64 {
    let mut best = 0
    for _ in 0..1000 {
        let cells = Vec::from([Cell { m: {0: 1} }; 2])
        let r = cells[0].m.len() + cells[1].m.len()
        if r > best {
            best = r
        }
    }
    best
}

fn through_field() -> i64 {
    let mut computers = #[]
    for _ in 0..5 {
        computers.push(Cell { m: {0: 1} })
    }
    let network = Network { computers: computers }
    let mut signal = 0
    for _ in 0..1000 {
        for i in 0..5 {
            signal += network.computers[i].m.len()
        }
    }
    signal
}

fn main() {
    println(from_array())
    println(through_field())
    let source = #[Cell { m: {0: 1} }]
    let mut copy = source.clone()
    copy[0].m.insert(9, 90)
    println(source[0].m.len())
    println(copy[0].m.len())

    let sets = #[#{1}]
    let mut set_copy = sets.clone()
    set_copy[0].insert(9)
    println(sets[0].len())
    println(set_copy[0].len())
}
";
    let expected = "2\n5000\n1\n2\n1\n2\n";
    let dir = fresh_dir("vec_of_map_field_structs");
    let path = write_source(&dir, "vec_of_map_field_structs", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    let jit = Command::new(gos_bin())
        .arg("run")
        .env("GOS_JIT_ONLY", "main")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn forced JIT");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn negative_index_into_a_parameter_reports_the_sequence_length_on_every_tier() {
    let src = r#"
fn poke(xs: Vec<i64>, i: i64) -> i64 {
    xs[i]
}

fn main() {
    println(f"{poke(#[1, 2], -1)}")
}
"#;
    let needle = "the len is 2 but the index is -1";
    let dir = fresh_dir("negative_index_param_len");
    let path = write_source(&dir, "negative_index_param_len", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(101), "vm stderr: {}", vm.1);
    assert!(vm.1.contains(needle), "vm stderr: {}", vm.1);

    let jit = Command::new(gos_bin())
        .arg("run")
        .arg(&path)
        .env("GOSSAMER_JIT_THRESHOLD", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn jit run");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(101), "jit stderr: {}", jit.1);
    assert!(jit.1.contains(needle), "jit stderr: {}", jit.1);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(101), "native stderr: {}", native.1);
        assert!(native.1.contains(needle), "native stderr: {}", native.1);
    }
}

#[test]
fn a_tail_call_whose_callee_calls_a_closure_leaves_no_frame_in_a_later_trace() {
    let src = r#"
use std::errors

fn create(n: i64) -> Result<i64, errors::Error> {
    let props = n
    let set = |k: i64| -> Result<(), errors::Error> {
        if k + props < 0 {
            return Err(errors::new("negative"))
        }
        Ok(())
    }
    set(1)?
    set(2)?
    Ok(n + 1)
}

fn check(n: i64) {
    if n < 0 {
        println(f"negative {n}")
    }
}

fn outer(n: i64) -> Result<i64, errors::Error> {
    check(n)
    create(n)
}

fn poke(xs: Vec<u8>, i: i64) -> u8 {
    xs[i]
}

fn run() -> Result<(), errors::Error> {
    let a = outer(1)?
    println(f"{poke(#[1u8], a - 100)}")
    Ok(())
}

fn main() {
    let _ = run()
}
"#;
    let dir = fresh_dir("tail_call_closure_trace");
    let path = write_source(&dir, "tail_call_closure_trace", src);
    let vm = Command::new(gos_bin())
        .arg("run")
        .arg("--no-jit")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos");
    let vm = run_with_timeout(vm);
    assert_eq!(vm.2, Some(101), "vm stderr: {}", vm.1);
    let frames: Vec<&str> =
        vm.1.lines()
            .filter_map(|line| line.trim().strip_prefix("at "))
            .map(|frame| frame.split(' ').next().unwrap_or(frame))
            .collect();
    assert_eq!(frames, ["main", "run", "poke"], "vm stderr: {}", vm.1);
}

#[test]
fn boxed_enum_field_reads_preserve_the_callers_containers() {
    let src = r#"
struct TabPanel { id: String, pages: Map<String, Widget>, tags: Set<String> }
enum Widget { Empty, Tabs(TabPanel), Child(Widget) }
impl Widget {
    fn id(&self) -> String {
        match self { Widget::Tabs(t) => t.id, _ => "" }
    }
    fn count(&self) -> i64 {
        match self { Widget::Tabs(t) => t.pages.len() + t.tags.len(), _ => 0 }
    }
}
fn main() {
    let mut pages: Map<String, Widget> = {}
    pages["page"] = Widget::Empty
    let mut tags: Set<String> = #{}
    tags.insert("kept")
    let widget = Widget::Tabs(TabPanel { id: "tabs", pages: pages, tags: tags })
    for _ in 0..32 {
        println("{} {}", widget.id(), widget.count())
    }
    println("original {} {}", pages.len(), tags.len())
}
"#;
    let dir = fresh_dir("boxed_enum_container_reads");
    let path = write_source(&dir, "boxed_enum_container_reads", src);
    let expected = format!("{}original 1 1\n", "tabs 2\n".repeat(32));
    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "VM stderr: {}", vm.1);
    assert_eq!(vm.0, expected);
    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn json_aggregate_copies_and_reads_keep_independent_handles() {
    let src = r#"
use std::encoding::json
struct Holder { raw: json::Value }
struct Nested { node: Holder }
enum Node { Empty, Payload(Holder), Next(Node) }
fn decoded(text: String) -> Holder { json::decode::<Holder>(text).unwrap() }
fn escaped() -> json::Value {
    let holder = decoded("{\"raw\":{\"escaped\":true}}")
    holder.raw
}
fn show(holder: Holder) -> String { json::encode(holder.raw).unwrap() }
fn enum_text(node: Node) -> String {
    match node { Node::Payload(holder) => show(holder), _ => "empty" }
}
fn main() {
    for _ in 0..4 {
        let raw = json::parse("{\"kept\":true}").unwrap()
        let first = Holder { raw: raw }
        let second = first
        let mut changed = second
        changed = decoded("{\"raw\":[1,2]}")
        println("{} {} {}", json::encode(raw).unwrap(), show(first), show(changed))
        let nested = Nested { node: first }
        let nested_copy = nested
        println("nested {}", show(nested_copy.node))
        let escaped = escaped()
        println("escaped {}", json::encode(escaped).unwrap())
        let holders = #[first, second]
        let held = holders[0]
        println("vec {} {}", show(held), show(holders[1]))
        let mut table: Map<i64, Holder> = {}
        table[1] = first
        let mapped = table.get(1).unwrap()
        println("map {} {}", show(mapped), show(table.get(1).unwrap()))
        let repeated = [first; 2]
        println("array {}", show(repeated[1]))
        let node = Node::Payload(first)
        println("enum {} {}", enum_text(node), enum_text(node))
    }
}
"#;
    let dir = fresh_dir("json_aggregate_owners");
    let path = write_source(&dir, "json_aggregate_owners", src);
    let expected = "{\"kept\":true} {\"kept\":true} [1,2]\nnested {\"kept\":true}\nescaped {\"escaped\":true}\nvec {\"kept\":true} {\"kept\":true}\nmap {\"kept\":true} {\"kept\":true}\narray {\"kept\":true}\nenum {\"kept\":true} {\"kept\":true}\n".repeat(4);
    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "VM stderr: {}", vm.1);
    assert_eq!(vm.0, expected);
    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn conditional_vector_queries_and_stored_string_extractions_preserve_values() {
    let src = r#"
struct Store { values: Map<String, String>, next: i64 }
struct Entry { value: String }
impl Store {
    fn get(&mut self, key: String) -> String {
        let value = match self.values.get(key) {
            Some(s) => s,
            None => { let s = f"value-{self.next}"; self.next += 1; self.values[key] = s; s }
        }
        let entry = Entry { value: value }
        entry.value
    }
}
enum Wire { Text(String), Items(String, Vec<Wire>) }
struct Item { value: String, children: Vec<String> }
fn interfaces(item: Item) -> Vec<String> {
    let mut names = #["Accessible"]
    if !item.value.is_empty() { names.push("Text") }
    names.map(|name| "org.a11y.atspi." + name)
}
fn describe(names: Vec<String>, children: Vec<String>) -> String { f"{names.len()}:{children.len()}" }
fn query(items: Map<String, Item>, path: String) -> Option<Vec<Wire>> {
    let children = if path == "namespace" { #["child"] } else { #[] }
    let supported = if path == "cache" { #["Cache"] }
        else if let Some(item) = items.get(path) { interfaces(item) }
        else if !children.is_empty() { #[] } else { return None }
    Some(#[Wire::Text(describe(supported, children))])
}
fn main() {
    let mut store = Store { values: {}, next: 1 }
    let items = { "item": Item { value: "value", children: #[] } }
    for _ in 0..4 {
        println(store.get("key"))
        for key in #["item", "cache", "namespace", "missing"] {
            match query(items, key) {
                Some(values) => if let Wire::Text(text) = values[0] { println(text) },
                None => println("none"),
            }
        }
    }
}
"#;
    let dir = fresh_dir("conditional_query_owners");
    let path = write_source(&dir, "conditional_query_owners", src);
    let expected = "value-1\n2:0\n1:0\n0:1\nnone\n".repeat(4);
    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "VM stderr: {}", vm.1);
    assert_eq!(vm.0, expected);
    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn statics_written_before_tier_up_keep_their_values_in_compiled_code() {
    let src = r#"
mod catalog {
    pub struct Catalog { pub table: Map<String, String> }

    static mut CURRENT: Catalog = Catalog { table: {} }

    pub fn install(c: Catalog) {
        unsafe { CURRENT = c }
    }

    pub fn tr(source: String) -> String {
        match unsafe { CURRENT }.table.get(source) {
            Some(t) => t
            None => source
        }
    }
}

static mut LIMIT: i64 = 0
static mut STEP: f64 = 0.0

fn labels(n: i64) -> i64 {
    let mut sum = 0
    for i in 0..n {
        sum += i + catalog::tr("Open").len()
    }
    sum
}

fn scaled(n: i64) -> i64 {
    let mut acc = 0
    for i in 0..n {
        unsafe { acc += i % LIMIT }
        unsafe { STEP += 0.5 }
    }
    acc
}

fn main() {
    unsafe { LIMIT = 7 }
    catalog::install(catalog::Catalog { table: {"Open": "Ouvrir"} })
    println(labels(1000))
    println(scaled(100000))
    unsafe { println(f"{STEP} {LIMIT}") }
}
"#;
    let expected = "505500
299995
50000 7
";
    let dir = fresh_dir("statics_written_before_tier_up");
    let path = write_source(&dir, "statics_written_before_tier_up", src);
    // `main` writes both statics and reaches their readers, so the default
    // tier-up compiles before `main` runs; the scalar statics are one cell
    // for both tiers, and the catalog is never written by bytecode.
    let child = Command::new(gos_bin())
        .arg("run")
        .arg(&path)
        .env("GOS_JIT_STATS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos");
    let (stdout, stderr, status) = run_with_timeout(child);
    assert_eq!(status, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, expected);
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("gos-jit-stats: compiled=")
                && !line.ends_with("compiled=0")),
        "the hot loop compiles: {stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mut_method_on_shared_row_element_writes_its_own_row() {
    // `#[row; 2]` builds rows sharing one buffer until a write. A `&mut self`
    // method called on `grid.cells[y][0]`, left as a call rather than inlined,
    // writes through the element pointer, so the row it was read from takes a
    // buffer of its own first: each row sees only its own push.
    let src = r#"
struct Cell {
    ns: Vec<i64> = #[]

    fn add(&mut self, v: i64) { self.ns.push(v) }
}

struct Grid {
    cells: Vec<Vec<Cell>>

    fn link(&mut self) {
        for y in 0..2 { self.cells[y][0].add(y) }
    }

    fn link_field(&mut self) {
        for y in 0..2 { self.cells[y][0].ns.push(y) }
    }
}

fn link_free(g: &mut Grid) {
    for y in 0..2 { g.cells[y][0].add(y) }
}

fn main() {
    let mut g = Grid { cells: #[#[Cell {}; 1]; 2] }
    g.link()
    println("method {} {}", g.cells[0][0].ns, g.cells[1][0].ns)

    let mut h = Grid { cells: #[#[Cell {}; 1]; 2] }
    h.link_field()
    println("field {} {}", h.cells[0][0].ns, h.cells[1][0].ns)

    let mut k = Grid { cells: #[#[Cell {}; 1]; 2] }
    link_free(&mut k)
    println("free {} {}", k.cells[0][0].ns, k.cells[1][0].ns)

    let mut m = Grid { cells: #[#[Cell {}; 1]; 2] }
    m.cells[0][0].add(0)
    m.cells[1][0].add(1)
    println("direct {} {}", m.cells[0][0].ns, m.cells[1][0].ns)

    let a: Vec<Cell> = #[Cell {}]
    let mut b = a
    b[0].add(1)
    println("copy {} {}", a[0].ns, b[0].ns)
}
"#;
    let expected = "method #[0] #[1]\nfield #[0] #[1]\nfree #[0] #[1]\ndirect #[0] #[1]\ncopy #[] #[1]\n";
    let dir = fresh_dir("mut_method_shared_row");
    let path = write_source(&dir, "mut_method_shared_row", src);
    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected, "vm");
    for release in [false, true] {
        let out = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&out).unwrap();
        let bin = build_native_with_flag(&path, &out, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected, "native release={release}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn map_counter_overflow_panics_at_the_value_width() {
    // A counter adds as `+` does: past its value type's bounds it panics,
    // whether the map holds `i64` or a narrower integer, on every tier.
    let cases = [
        (
            "wide",
            "fn main() {\n    let mut m: Map<i64, i64> = Map::new()\n    m.insert(1, 9223372036854775800)\n    println(m.inc(1, 7))\n    println(m.inc(1))\n}\n",
            "9223372036854775807\n",
        ),
        (
            "narrow",
            "fn main() {\n    let mut m: Map<String, u8> = Map::new()\n    println(m.inc(\"k\", 255))\n    println(m.inc(\"k\"))\n}\n",
            "255\n",
        ),
        (
            "written",
            "fn main() {\n    let mut m: Map<u32, i16> = Map::new()\n    m.insert(1, 32767)\n    println(m[1])\n    m.insert(1, m.get_or(1, 0) + 1)\n}\n",
            "32767\n",
        ),
    ];
    for (tag, src, expected) in cases {
        let dir = fresh_dir(&format!("map_counter_overflow_{tag}"));
        let path = write_source(&dir, tag, src);
        let vm = run_vm(&path);
        assert_eq!(vm.0, expected, "vm {tag}");
        assert_eq!(vm.2, Some(101), "vm {tag} stderr: {}", vm.1);
        assert!(vm.1.contains("attempt to add with overflow"), "vm {tag}: {}", vm.1);
        let bin = build_native_with_flag(&path, &dir, true).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.0, expected, "native {tag}");
        assert_eq!(native.2, Some(101), "native {tag} stderr: {}", native.1);
        assert!(native.1.contains("attempt to add with overflow"), "native {tag}: {}", native.1);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn destructured_vec_shared_and_returned_from_a_loop_stays_alive_across_tiers() {
    let src = r"
fn make(i: i64) -> Vec<u8> {
    let mut v: Vec<u8> = #[]
    for k in 0..10 {
        v.push((48 + k + i) as% u8)
    }
    v
}

fn pair(i: i64) -> (i64, Vec<u8>) {
    (i, make(i))
}

fn eat(b: Vec<u8>) -> i64 {
    b.len()
}

fn next(i: i64) -> Option<Vec<u8>> {
    let mut n = 0
    loop {
        let tag, msg = pair(i + n)
        n += tag - tag + 1
        if n == 1 {
            n += eat(msg)
        } else if n > 20 {
            let payload = msg
            return Some(payload)
        }
    }
}

fn main() {
    let mut total: Vec<u8> = #[]
    for i in 0..3 {
        if let Some(c) = next(i) {
            total.extend(c)
        }
    }
    println(total.len())
    println(total[29])
}
";
    let expected = "30\n79\n";
    let dir = fresh_dir("destructured_vec_shared_and_returned");
    let path = write_source(&dir, "destructured_vec_shared_and_returned", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    let jit = Command::new(gos_bin())
        .arg("run")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos run");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn or_insert_of_a_counted_value_keeps_its_own_share_across_tiers() {
    let src = r#"
enum K { A, B(i64) }

fn show(k: K) -> i64 {
    match k {
        K::B(v) => v
        K::A => -1
    }
}

fn main() {
    let mut kinds: Map<i64, K> = Map::new()
    let first = show(kinds.or_insert(3, K::B(4)))
    let mut lists: Map<i64, Vec<i64>> = Map::new()
    let made = lists.or_insert(1, #[7, 8]).len()
    let mut others = #[]
    for i in 0..20000 {
        others.push(K::B(100 + i))
        others.push(K::B(i))
    }
    let again = show(kinds.or_insert(3, K::B(9)))
    println(f"{first} {again} {show(kinds[3])} {made} {lists[1]} {others.len()}")
}
"#;
    let expected = "4 4 4 2 #[7, 8] 40000\n";
    let dir = fresh_dir("or_insert_counted_value");
    let path = write_source(&dir, "or_insert_counted_value", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    let jit = Command::new(gos_bin())
        .arg("run")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos run");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A `json::Value` a loop destructures out of a tuple element (`for (k, v) in
/// members`) is the vector's, which reclaims it; the loop's binding takes no
/// share of its own, kept or returned or stored, on every tier.
#[test]
fn json_value_destructured_from_a_tuple_element_is_the_vectors() {
    let src = r#"
use std::encoding::json

struct Holder {
    value: json::Value
}

fn obj(members: Vec<(String, json::Value)>) -> i64 {
    let mut n = 0
    for (k, _v) in members {
        n += k.len()
    }
    n
}

fn first(members: Vec<(String, json::Value)>) -> json::Value {
    for (_k, v) in members {
        return v
    }
    json::Value::Null
}

fn hold(members: Vec<(String, json::Value)>) -> Vec<Holder> {
    let mut out = Vec::new()
    for (_k, v) in members {
        out.push(Holder { value: v })
    }
    out
}

fn build(id: json::Value) -> Vec<(String, json::Value)> {
    #[("id", id), ("x", json::Value::Int(1))]
}

fn main() {
    let mut i = 0
    while i < 200 {
        let n = obj(build(json::Value::Null))
        let f = first(build(json::Value::String("a")))
        let h = hold(build(json::Value::Bool(true)))
        if i == 199 {
            println(f"{n} {f} {h.len()} {h[0].value} {h[1].value}")
        }
        i += 1
    }
}
"#;
    let expected = "3 a 2 true 1\n";
    let dir = fresh_dir("json_tuple_element");
    let path = write_source(&dir, "json_tuple_element", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    let jit = Command::new(gos_bin())
        .arg("run")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos run");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

/// `?` inside a closure stored in a struct field and called after the
/// function that built it returned: the `Err` / `None` the desugar spells by
/// name is a constructor, never a captured variable, on every tier.
#[test]
fn question_mark_in_a_stored_closure_captures_no_constructor() {
    let src = r#"
struct HttpError {
    code: i64
    text: String
}

struct Tool {
    run: Fn(i64) -> Result<i64, HttpError>
    named: Fn(i64) -> Result<String, String>
    first: Fn(Vec<i64>) -> Option<i64>
}

fn fails(n: i64) -> Result<i64, String> {
    if n > 0 { Err(f"bad {n}") } else { Ok(n) }
}

fn to_http(e: String) -> HttpError {
    HttpError { code: 400, text: e }
}

fn make(prefix: String) -> Tool {
    Tool {
        run: |n| {
            let v = fails(n).map_err(to_http)?
            Ok(v + 1)
        }
        named: |n| {
            let v = fails(n).map_err(|e| f"{prefix}: {e}")?
            Ok(f"{prefix} {v}")
        }
        first: |xs| {
            let head = xs.first()?
            Some(head * 10)
        }
    }
}

fn main() {
    let t = make("tool")
    for n in [1, 0] {
        match (t.run)(n) {
            Ok(v) => println(f"run ok {v}")
            Err(e) => println(f"run err {e.code} {e.text}")
        }
        match (t.named)(n) {
            Ok(v) => println(f"named ok {v}")
            Err(e) => println(f"named err {e}")
        }
    }
    println(f"{(t.first)(#[4, 5]):?} {(t.first)(#[]):?}")
}
"#;
    let expected = "run err 400 bad 1\nnamed err tool: bad 1\nrun ok 1\nnamed ok tool 0\nSome(40) None\n";
    let dir = fresh_dir("stored_closure_question_mark");
    let path = write_source(&dir, "stored_closure_question_mark", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    let jit = Command::new(gos_bin())
        .arg("run")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos run");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A closure taking `&mut` of a two-word carrier (`|s| *s = None`, and the edit a drop type's field write runs through) writes through the address it is handed, on every tier.
#[test]
fn mut_carrier_closure_writes_through_its_address() {
    let src = r#"
struct Holder: Drop {
    held: Option<String>
    count: i64

    fn drop(&mut self) {
        println(f"drop {self.count}")
    }
}

fn clear(h: &mut Holder) {
    h.count = 2
    h.held = None
}

fn main() {
    let mut h = Holder { held: Some("x"), count: 1 }
    clear(&mut h)
    println(f"{h.held:?} {h.count}")
    let mut slot: Option<String> = Some("y")
    let reset: Fn(&mut Option<String>) = |s| *s = None
    reset(&mut slot)
    println(f"{slot:?}")
}
"#;
    let expected = "None 2\nNone\ndrop 2\n";
    let dir = fresh_dir("mut_carrier_closure_writes_through_its_address");
    let path = write_source(&dir, "mut_carrier_closure_writes_through_its_address", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    let jit = Command::new(gos_bin())
        .arg("run")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos run");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

/// `response.body` stored in a struct and returned through `Ok(..)?` is a string of its own, alive after the response is gone, on every tier.
#[test]
fn response_body_in_a_struct_outlives_the_response() {
    let src = r#"
use std::http
use std::errors

struct Holder {
    text: String
}

fn held() -> Holder {
    let r = http::Response::text(201, "made")
    Holder { text: r.body }
}

fn wrapped() -> Result<Holder, errors::Error> {
    Ok(held())
}

fn run() -> Result<(), errors::Error> {
    let mut churn: Vec<String> = #[]
    let h = wrapped()?
    for i in 0..50 {
        churn.push(f"yyyy{i}")
    }
    println(f"[{h.text}]")
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        println(f"{e}")
    }
}
"#;
    let expected = "[made]\n";
    let dir = fresh_dir("response_body_in_a_struct_outlives_the_response");
    let path = write_source(&dir, "response_body_in_a_struct_outlives_the_response", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected);

    let jit = Command::new(gos_bin())
        .arg("run")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos run");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected);

    for release in [false, true] {
        let scratch = dir.join(if release { "release" } else { "debug" });
        fs::create_dir_all(&scratch).unwrap();
        let bin = build_native_with_flag(&path, &scratch, release).expect("native build");
        let native = run_native(&bin);
        assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
        assert_eq!(native.0, expected);
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A struct carrying an `http::ResponseStream` sent over a channel to a
/// long-lived worker must stream on every tier: the receiver's handle and
/// the fields beside it must survive the send, and the body must close.
#[test]
fn aggregate_with_response_stream_over_channel_streams_on_all_tiers() {
    let src = r#"
use std::{errors, http, sync, time}

struct Job {
    body: http::ResponseStream
    label: String
    delay_ms: i64
}

fn worker(rx: sync::Receiver<Job>) {
    while let Some(job) = rx.recv() {
        let _ = job.body.write("data: shell\n\n")
        time::sleep(job.delay_ms)
        let _ = job.body.write("data: " + job.label + "\n\n")
        job.body.close()
    }
}

struct App {
    tx: sync::Sender<Job>
}

impl http::Handler for App {
    fn serve(&self, _r: http::Request) -> Result<http::Response, errors::Error> {
        let body = http::ResponseStream::new()
        self.tx.send(Job { body, label: "fragment", delay_ms: 50 })
        Ok(http::Response::stream(200, "text/event-stream", body))
    }
}

fn run(s: http::Server, app: App) { let _ = s.serve(app) }

fn main() -> Result<(), errors::Error> {
    let tx, rx = sync::channel_unbounded::<Job>()
    spawn(|| worker(rx))
    let s = http::Server::new()
    s.listen("127.0.0.1:0")?
    let addr = s.addr()
    let app = App { tx: tx }
    spawn(|| run(s, app))
    time::sleep(300)
    match http::stream("GET", format("http://{}/events", addr), "", Vec::from([])) {
        Ok(stream) => {
            let mut all = ""
            while let Some(chunk) = stream.next_chunk(8192) {
                all += String::from_utf8(chunk).unwrap_or("?")
            }
            println("body={:?}", all)
        }
        Err(e) => println("error: {}", e)
    }
    println("main done")
    let _ = s.shutdown(1000)
    Ok(())
}
"#;
    let dir = fresh_dir("stream_aggregate_channel");
    let path = write_source(&dir, "stream_aggregate_channel", src);

    let vm = run_vm(&path);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert!(
        vm.0.contains("data: shell") && vm.0.contains("data: fragment"),
        "vm: expected shell+fragment, got: {:?}",
        vm.0
    );

    let jit = Command::new(gos_bin())
        .arg("run")
        .env("GOSSAMER_JIT_THRESHOLD", "1")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn forced JIT");
    let jit = run_with_timeout(jit);
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert!(
        jit.0.contains("data: shell") && jit.0.contains("data: fragment"),
        "jit: expected shell+fragment, got: {:?}",
        jit.0
    );

    let scratch = dir.join("release");
    fs::create_dir_all(&scratch).unwrap();
    let bin = build_native_release(&path, &scratch).expect("llvm release build");
    let native = run_native(&bin);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert!(
        native.0.contains("data: shell") && native.0.contains("data: fragment"),
        "native: expected shell+fragment, got: {:?}",
        native.0
    );
}
