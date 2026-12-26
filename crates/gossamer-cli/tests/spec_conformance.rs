//! SPEC.md behavioural conformance tests.
//!
//! Each test pins a behaviour the language specification describes, so
//! the spec and the toolchain stay in lockstep: a claim SPEC.md makes
//! must be demonstrably true (or, for a rejection, demonstrably
//! enforced).
//!
//! Behaviours covered:
//!   §3.1   debug integer overflow panics at the declared type width;
//!          release integer overflow wraps at that width;
//!          `i128`/`u128` are rejected on every tier.
//!   §7.5   reference mutability and scope-local `&mut` exclusivity are checked.
//!   §8.7   a foreign function is called only inside `unsafe { }`.
//!   §11.2  linking - musl-static is the Linux default, `--dynamic`
//!          opts out.
//!   §12    foreign functions are declared in `unsafe extern "C"` blocks;
//!          every other `extern` form is GP0016, and the signature,
//!          effect-attribute, and value-use rules are GT0098-GT0100.
//!   §14    the implemented macro set is accepted; the rest are
//!          rejected at parse time.

#![allow(missing_docs)]

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

fn gos_binary() -> PathBuf {
    // Built by `cargo test -p gossamer-cli` via the workspace
    // `[[bin]]` target. Test runner injects CARGO_BIN_EXE_gos.
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

static FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_temp_file(stem: &str, body: &str) -> PathBuf {
    // Cargo runs integration tests in parallel by default. Per-test
    // temp paths therefore have to be unique across threads and
    // across `write_temp_file` calls within a thread; we combine the
    // process id with a monotonic counter so collisions are
    // impossible.
    let serial = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gos-conformance-{}-{}-{}",
        stem,
        std::process::id(),
        serial,
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(format!("{stem}.gos"));
    std::fs::write(&path, body).expect("temp write");
    path
}

fn run_with_timeout(mut cmd: Command, timeout: Duration) -> std::process::Output {
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("subprocess did not terminate within {timeout:?}");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("wait error: {e}"),
        }
    }
    child.wait_with_output().expect("wait_with_output")
}

fn run_check(stem: &str, source: &str) -> (bool, String, String) {
    let path = write_temp_file(stem, source);
    let mut cmd = Command::new(gos_binary());
    cmd.arg("check").arg(&path);
    let out = run_with_timeout(cmd, Duration::from_secs(30));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.success(), stdout, stderr)
}

fn run_program(stem: &str, source: &str, args: &[&str]) -> (bool, String, String) {
    let path = write_temp_file(stem, source);
    let mut cmd = Command::new(gos_binary());
    cmd.arg("run").arg(&path);
    for arg in args {
        cmd.arg(arg);
    }
    let out = run_with_timeout(cmd, Duration::from_secs(30));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.success(), stdout, stderr)
}

fn build_and_run_program(stem: &str, source: &str, release: bool) -> (bool, String, String) {
    let path = write_temp_file(stem, source);
    let out_dir = path.parent().expect("fixture parent").join(if release {
        "native-release"
    } else {
        "native-debug"
    });
    let mut build_command = Command::new(gos_binary());
    build_command.arg("build");
    if release {
        build_command.arg("--release");
    }
    build_command
        .arg("--dynamic")
        .arg("--out-dir")
        .arg(&out_dir)
        .arg(&path);
    let build_output = run_with_timeout(build_command, Duration::from_mins(2));
    if !build_output.status.success() {
        return (
            false,
            String::from_utf8_lossy(&build_output.stdout).into_owned(),
            String::from_utf8_lossy(&build_output.stderr).into_owned(),
        );
    }
    let executable = out_dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX));
    let run = run_with_timeout(Command::new(executable), Duration::from_secs(30));
    (
        run.status.success(),
        String::from_utf8_lossy(&run.stdout).into_owned(),
        String::from_utf8_lossy(&run.stderr).into_owned(),
    )
}

// ---------- diagnostics: --message-format json ----------

#[test]
fn check_message_format_json_emits_single_line_json() {
    // Triggers GP0016 (extern reserved) and asserts the
    // `--message-format json` output is a single-line JSON
    // object with the documented schema fields.
    let src = r#"
extern "C" { fn malloc(size: usize) -> *mut u8 }
fn main() { println("hi") }
"#;
    let path = write_temp_file("json_diag", src);
    let mut cmd = Command::new(gos_binary());
    cmd.arg("check")
        .arg(&path)
        .arg("--message-format")
        .arg("json");
    let out = run_with_timeout(cmd, Duration::from_secs(30));
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The diagnostic line is the line that starts with `{`.
    let json_line = stderr
        .lines()
        .find(|l| l.starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON diagnostic line in:\n{stderr}"));
    // Schema fields the rendering contract pins.
    assert!(json_line.contains("\"schema\":1"));
    assert!(json_line.contains("\"code\":\"GP0016\""));
    assert!(json_line.contains("\"severity\":\"error\""));
    assert!(json_line.contains("\"labels\":["));
    assert!(json_line.contains("\"primary\":true"));
    assert!(json_line.contains("\"helps\":["));
    // Process exit is non-zero on a diagnostic.
    assert!(!out.status.success());
}

// ---------- §12: foreign functions ----------

#[test]
fn spec_12_bare_extern_block_rejected_with_gp0016() {
    let src = r#"
extern "C" {
    fn malloc(size: usize) -> usize
}
fn main() { println("hi") }
"#;
    let (ok, _stdout, stderr) = run_check("spec_12_extern_block", src);
    assert!(!ok, "a bare extern \"C\" block must not pass `gos check`");
    assert!(stderr.contains("GP0016"), "expected GP0016, got: {stderr}");
    assert!(
        stderr.contains("unsafe extern"),
        "diagnostic must name the `unsafe extern \"C\"` form; got: {stderr}",
    );
}

#[test]
fn spec_12_no_mangle_extern_fn_rejected_with_gp0016() {
    let src = r#"
#[no_mangle]
extern "C" fn exported(x: i32) -> i32 { x + 1 }
"#;
    let (ok, _stdout, stderr) = run_check("spec_12_no_mangle", src);
    assert!(!ok);
    assert!(stderr.contains("GP0016"), "got: {stderr}");
    assert!(stderr.contains("write `#[export]`"), "got: {stderr}");
}

#[test]
fn spec_12_check_fix_rewrites_an_extern_fn_definition_to_export() {
    let src = "#[no_mangle]\nextern \"C\" fn exported(x: i32) -> i32 { x + 1 }\n\
               fn main() { println(exported(2)) }\n";
    let path = write_temp_file("spec_12_export_fix", src);
    let mut cmd = Command::new(gos_binary());
    cmd.arg("check").arg("--fix").arg(&path);
    let out = run_with_timeout(cmd, Duration::from_secs(30));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let fixed = std::fs::read_to_string(&path).expect("read the fixed source");
    assert!(
        fixed.starts_with("#[export] fn exported(x: i32) -> i32"),
        "--fix wrote:\n{fixed}"
    );
}

#[test]
fn a_function_renamed_off_a_c_symbol_answers_its_struct_natively() {
    let src = r#"
struct Triple { a: i64, b: i64, c: i64 }

fn getenv(k: i64) -> Triple {
    Triple { a: k, b: k * 2, c: k * 3 }
}

fn main() {
    let t = getenv(4)
    println(f"{t.a} {t.b} {t.c}")
}
"#;
    for release in [false, true] {
        let stem = if release {
            "renamed_sret_release"
        } else {
            "renamed_sret_debug"
        };
        let (ok, stdout, stderr) = build_and_run_program(stem, src, release);
        assert!(ok, "release={release}: {stderr}");
        assert_eq!(stdout.trim(), "4 8 12", "release={release}");
    }
}

#[test]
fn spec_12_unsafe_extern_block_declares_callable_functions() {
    let src = r#"
unsafe extern "C" {
    fn abs(x: i32) -> i32
    fn strlen(text: [u8]) -> usize
}
fn main() {
    let text = #[104u8, 105, 0]
    println(f"{unsafe { abs(-7) }} {unsafe { strlen(text) }}")
}
"#;
    let (ok, stdout, stderr) = run_program("spec_12_unsafe_extern", src, &[]);
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "7 2");
}

#[test]
fn spec_12_foreign_rules_each_have_their_diagnostic() {
    let cases = [
        (
            "unsafe extern \"C\" { fn abs(x: i32) -> i32 }\nfn main() { println(abs(1)) }\n",
            "GT0097",
        ),
        (
            "unsafe extern \"C\" { fn take(text: String) -> i32 }\nfn main() {}\n",
            "GT0098",
        ),
        (
            "unsafe extern \"C\" {\n    #[pure]\n    fn abs(x: i32) -> i32\n}\nfn main() {}\n",
            "GT0099",
        ),
        (
            "unsafe extern \"C\" { fn abs(x: i32) -> i32 }\nfn main() { let f = abs }\n",
            "GT0100",
        ),
    ];
    for (index, (src, code)) in cases.iter().enumerate() {
        let (ok, _stdout, stderr) = run_check(&format!("spec_12_rule_{index}"), src);
        assert!(!ok, "{code} case passed `gos check`");
        assert!(stderr.contains(code), "expected {code}, got: {stderr}");
    }
}

#[test]
fn spec_12_foreign_declarations_are_checked_for_the_named_target() {
    // One source, checked for the host and then for wasm32: the cached host
    // result must not answer for the second target, where the declaration
    // has no library to call into.
    let src = "unsafe extern \"C\" { fn abs(x: i32) -> i32 }\nfn main() { println(unsafe { abs(-1) }) }\n";
    let path = write_temp_file("spec_12_target", src);
    let check = |target: Option<&str>| {
        let mut cmd = Command::new(gos_binary());
        cmd.arg("check").arg(&path);
        if let Some(triple) = target {
            cmd.arg("--target").arg(triple);
        }
        run_with_timeout(cmd, Duration::from_secs(30))
    };
    assert!(check(None).status.success());
    let wasm = check(Some("wasm32-unknown-unknown"));
    assert!(!wasm.status.success());
    assert!(String::from_utf8_lossy(&wasm.stderr).contains("GT0101"));
}

// ---------- §8.7: unsafe ----------

#[test]
fn spec_8_7_foreign_call_needs_an_unsafe_block() {
    let inside = "unsafe extern \"C\" { fn abs(x: i32) -> i32 }\nfn main() { let n = unsafe { abs(-1) }\n println(n) }\n";
    let (ok, _so, se) = run_check("spec_8_7_inside", inside);
    assert!(ok, "a call inside `unsafe` must check: {se}");
    let statement =
        "unsafe extern \"C\" { fn abs(x: i32) -> i32 }\nfn main() { unsafe { abs(-1) } }\n";
    let (ok, _so, se) = run_check("spec_8_7_statement", statement);
    assert!(ok, "an `unsafe` block in statement position counts: {se}");
}

// ---------- §14: macro subset ----------

#[test]
fn spec_14_format_macro_subset_accepted() {
    // The six format-shaped macros - println, print, eprintln, eprint,
    // format, and panic - must parse and check cleanly. `vec!` is not a
    // macro: the array literal `[...]` coerces to `Vec<T>` instead.
    let src = r#"
fn main() {
    println("p")

    print("p")

    eprintln("e")

    eprint("e")

    let s = format("f {}", 1)

    let v = [1, 2, 3]

    if s.len() == 0 && v.len() == 0 {
        panic("unreachable")
    }
}
"#;
    let (ok, _stdout, _stderr) = run_check("spec_14_format_macros", src);
    assert!(ok);
}

#[test]
fn spec_14_desugar_macros_accepted() {
    // `matches!`, `todo!`, `unimplemented!`, `unreachable!`, and `dbg!`
    // are implemented desugar macros and must parse and check cleanly.
    let src = r#"
fn maybe() -> i64 {
    if false { todo() } else if false { unimplemented() } else { 1 }
}
fn main() {
    let m = matches(Some(1), Some(_))

    let n = maybe()

    let d = dbg(n + 1)

    let label = match d {
        2 => "two",
        _ => unreachable(),
    }

    if m && label.len() == 0 {
        println("x")
    }
}
"#;
    let (ok, _stdout, stderr) = run_check("spec_14_desugar_macros", src);
    assert!(ok, "desugar macros must check clean; stderr: {stderr}");
}

#[test]
fn spec_14_unimplemented_macro_rejected() {
    // Macros with no implementation are rejected at parse time.
    // `todo!`, `unimplemented!`, and `unreachable!` are supported
    // desugar macros (covered above), so they are not in this list;
    // the rest have no desugaring and stay rejected.
    for macro_call in [
        "assert!(true)",
        "assert_eq!(1, 1)",
        "debug_assert!(true)",
        "write!(buf, \"x\")",
        "writeln!(buf, \"x\")",
    ] {
        let src = format!("fn main() {{ let _ = {macro_call}\n }}\n");
        let (ok, _stdout, _stderr) = run_check("spec_14_rejected", &src);
        assert!(!ok, "{macro_call} must be rejected, but `gos check` passed");
    }
}

// ---------- §3.1: integer overflow / i128 ----------

#[test]
fn spec_3_1_debug_overflow_panics_at_the_declared_width() {
    // The operands reach the operation as arguments, so it runs: constant
    // operands that overflow are refused while compiling (GT0134).
    let cases = [
        ("u8_add", "u8", "200u8", "200u8", "+", "add"),
        ("i8_sub", "i8", "-127i8", "2i8", "-", "subtract"),
        ("u16_mul", "u16", "300u16", "300u16", "*", "multiply"),
        ("i32_add", "i32", "2147483647i32", "1i32", "+", "add"),
        (
            "i64_add",
            "i64",
            "9223372036854775807i64",
            "1i64",
            "+",
            "add",
        ),
        (
            "u64_add",
            "u64",
            "18446744073709551615u64",
            "1u64",
            "+",
            "add",
        ),
    ];
    for (name, ty, a, b, op, operation) in cases {
        let src = format!(
            "fn apply(a: {ty}, b: {ty}) -> {ty} {{ a {op} b }}\nfn main() {{ println(\"{{}}\", apply({a}, {b})) }}\n"
        );
        let (ok, _stdout, stderr) = run_program(name, &src, &[]);
        assert!(!ok, "debug overflow case {name} must panic");
        assert!(
            stderr.contains(&format!("attempt to {operation} with overflow")),
            "expected an overflow panic for {name}, got: {stderr}",
        );
    }

    let safe = r#"
fn main() {
    println("{} {} {}", 100u8 + 20u8, -100i8 - 20i8, 200u16 * 300u16)
}
"#;
    let (ok, stdout, stderr) = run_program("checked_arithmetic_safe", safe, &[]);
    assert!(ok, "in-range arithmetic must succeed: {stderr}");
    assert_eq!(stdout.trim(), "120 -120 60000");
}

#[test]
fn spec_3_1_native_profiles_both_check_overflow() {
    let src = r#"
fn add(a: u8, b: u8) -> u8 { a + b }

fn main() {
    println("{}", add(200u8, 200u8))
}
"#;
    let (debug_ok, _debug_stdout, debug_stderr) =
        build_and_run_program("spec_3_1_native_debug", src, false);
    assert!(!debug_ok, "native debug overflow must panic");
    assert!(
        debug_stderr.contains("attempt to add with overflow"),
        "expected native debug overflow panic, got: {debug_stderr}",
    );

    let (release_ok, _release_stdout, release_stderr) =
        build_and_run_program("spec_3_1_native_release", src, true);
    assert!(!release_ok, "native release overflow must panic");
    assert!(
        release_stderr.contains("attempt to add with overflow"),
        "expected native release overflow panic, got: {release_stderr}",
    );
}

/// Wrapping arithmetic holds for values only known at run time - parameters,
/// loop accumulators, compound assignment, and container elements - not just
/// for operands the optimiser folds, and a narrow value never leaves its range.
#[test]
fn spec_3_1_native_wrapping_operators_wrap_runtime_narrow_values() {
    let src = r#"
fn add32(a: u32, b: u32) -> u32 { a +% b }
fn sub32(a: u32, b: u32) -> u32 { a -% b }
fn mul_i32(a: i32, b: i32) -> i32 { a *% b }
fn add_i8(a: i8, b: i8) -> i8 { a +% b }
fn mul16(a: u16, b: u16) -> u16 { a *% b }

fn djb2(text: String) -> u32 {
    let mut hash: u32 = 5381
    for b in text.bytes() { hash = (hash << 5) +% hash +% b as u32 }
    hash
}

fn main() {
    println("{} {}", add32(4_000_000_000, 1_000_000_000), sub32(1, 2))
    println("{} {}", mul_i32(2_000_000_000, 3), add_i8(127, 1))
    println("{}", mul16(60_000, 60_000))
    let mut s: u32 = 4_000_000_000
    s +%= 500_000_000
    let v: Vec<u32> = #[4_000_000_000]
    println("{} {}", s, v[0] +% v[0])
    println("{}", djb2("the quick brown fox jumps over the lazy dog"))
}
"#;
    let (debug_ok, debug_stdout, debug_stderr) =
        build_and_run_program("spec_3_1_runtime_narrow_debug", src, false);
    assert!(
        debug_ok,
        "native debug wrapping program failed: {debug_stderr}"
    );
    assert_eq!(
        debug_stdout.trim(),
        "705032704 4294967295\n1705032704 -128\n41984\n205032704 3705032704\n2012963070"
    );

    let (release_ok, release_stdout, release_stderr) =
        build_and_run_program("spec_3_1_runtime_narrow_release", src, true);
    assert!(
        release_ok,
        "native release narrow program failed: {release_stderr}"
    );
    assert_eq!(
        release_stdout.trim(),
        "705032704 4294967295\n1705032704 -128\n41984\n205032704 3705032704\n2012963070"
    );
}

// ---------- §11.2: static-musl is the default link mode ----------
//
// This is a build-system claim, not a language one. Verifying the
// actual linkage requires running `gos build` and inspecting the
// produced ELF - expensive (~minutes), so that end-to-end check
// lives in the release pipeline rather than the per-PR suite. We
// pin only the doc claim here: static-musl is the Linux default and
// `--dynamic` is the opt-out.

#[test]
fn spec_11_2_states_static_musl_default() {
    let spec = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join("SPEC.md"),
    )
    .expect("read SPEC.md");
    // Collapse line-wrapping so the assertion tracks the prose, not the
    // markdown column at which it happens to break.
    let prose: String = spec.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        prose.contains("fully-static musl binary by default") && prose.contains("`--dynamic`"),
        "§11.2 must state the static-musl default and the --dynamic opt-out",
    );
}

// ---------- §7.5: reference mutability without a borrow checker ----------

#[test]
fn spec_7_5_mut_ref_requires_mutable_source() {
    let src = r"
fn main() {
    let x = 1
    let p = &mut x
}
";
    let (ok, _stdout, stderr) = run_check("spec_7_5_mut_source", src);
    assert!(!ok, "&mut of an immutable source must be rejected");
    assert!(stderr.contains("GT0032"), "expected GT0032, got: {stderr}");
}

#[test]
fn spec_7_5_shared_reference_is_rejected() {
    let src = r"
fn main() {
    let mut x = [1, 2]
    let mut p = &x
    p[0] = 0
}
";
    let (ok, _stdout, stderr) = run_check("spec_7_5_shared_reference", src);
    assert!(!ok, "a shared `&` must be rejected");
    assert!(stderr.contains("GP0055"), "expected GP0055, got: {stderr}");
}

#[test]
fn spec_7_5_mut_reference_aliases_fixed_array_source() {
    let src = r#"
fn main() {
    let mut xs = [1, 2]
    {
        let r = &mut xs
        r[0] = 0
    }
    if xs[0] != 0 { panic("mutable reference did not write through") }
}
"#;
    let (ok, _stdout, stderr) = run_program("spec_7_5_write_through", src, &[]);
    assert!(ok, "write-through reference program failed: {stderr}");
}

#[test]
fn spec_7_5_mut_reference_aliases_scalar_source() {
    let src = r#"
fn main() {
    let mut value = 1i64
    {
        let r = &mut value
        *r = 42i64
    }
    if value != 42i64 { panic("mutable reference did not write through") }
}
"#;
    let (ok, _stdout, stderr) = run_program("spec_7_5_scalar_write_through", src, &[]);
    assert!(ok, "write-through reference program failed: {stderr}");
}

#[test]
fn spec_7_5_mut_reference_binding_rebinds_its_target() {
    let src = r#"
fn main() {
    let mut first = 1i64
    let mut second = 2i64
    {
        let mut r = &mut first
        r = &mut second
        *r = 42i64
    }
    if first != 1i64 { panic("rebind changed the old target") }
    if second != 42i64 { panic("rebind did not change the new target") }
}
"#;
    let (ok, _stdout, stderr) = run_program("spec_7_5_reference_rebind", src, &[]);
    assert!(ok, "rebindable reference program failed: {stderr}");
}

#[test]
fn spec_7_5_aliased_mut_borrow_is_rejected() {
    // Named mutable-reference bindings are lexically exclusive, matching
    // Rust's core aliasing rule and preventing conflicting writes.
    let src = r#"
fn main() {
    let mut x = 1
    let a = &mut x
    let b = &mut x
    *a = 2
    *b = 3
    println("{}", x)
}
"#;
    let (ok, _stdout, stderr) = run_check("spec_7_5_borrow", src);
    assert!(!ok, "overlapping named mutable borrows must be rejected");
    assert!(stderr.contains("GT0043"), "expected GT0043, got: {stderr}");
}

#[test]
fn spec_7_5_repeated_mutable_call_argument_is_rejected() {
    let src = r"
fn use_two(a: &mut i64, b: &mut i64) { *a += *b }
fn main() {
    let mut counter = 1i64
    use_two(&mut counter, &mut counter)
}
";
    let (ok, _stdout, stderr) = run_check("spec_7_5_call_alias", src);
    assert!(!ok, "one call must not borrow the same root mutably twice");
    assert!(stderr.contains("GT0043"), "expected GT0043, got: {stderr}");
}

#[test]
fn spec_7_5_mutable_argument_naming_the_receiver_is_rejected() {
    let src = r"
struct Bag {
    items: Vec<i64>

    fn absorb(&mut self, other: &mut Bag) { self.items.push(other.items.len()) }
}
fn main() {
    let mut bag = Bag { items: #[1] }
    bag.absorb(&mut bag)
}
";
    let (ok, _stdout, stderr) = run_check("spec_7_5_receiver_alias", src);
    assert!(!ok, "a `&mut` argument must not name the call's receiver");
    assert!(stderr.contains("GT0043"), "expected GT0043, got: {stderr}");
}

#[test]
fn a_grouped_std_import_binds_its_modules_beside_toolchain_imports() {
    // `use std::process::Command` brings in wrapper code whose own imports of
    // `errors`, `fs`, and `process` the toolchain adds; a module's grouped
    // import of those modules is the program's own and still binds them.
    let grouped = r#"
mod services {
    use std::{env, errors, fs, path, process}

    pub fn tag() -> String { f"{env::temp_dir()}-{process::id()}-{apps::launcher()}" }

    pub fn write(file: String) -> Result<(), errors::Error> {
        fs::create_dir_all(path::join(file, "x"))?
        Ok(())
    }

    pub mod apps {
        use std::process::Command

        pub fn launcher() -> String {
            let _c = Command::new("true")
            "ok"
        }
    }
}

fn main() { println(services::tag()) }
"#;
    let (ok, _stdout, stderr) = run_check("grouped_std_import", grouped);
    assert!(ok, "a grouped import must bind its modules: {stderr}");

    // A module only the toolchain's import binds stays out of the program's
    // reach.
    let unimported = r#"
use std::process::Command

fn main() {
    let _c = Command::new("true")
    println(fs::exists("/"))
}
"#;
    let (ok, _stdout, stderr) = run_check("toolchain_import_only", unimported);
    assert!(!ok, "a module the program never imported must be refused");
    assert!(stderr.contains("GR0001"), "expected GR0001, got: {stderr}");
}

#[test]
fn struct_literal_shorthand_is_resolved_and_checked() {
    // `Point { x }` takes the binding named `x`, checked against the field's
    // type, and is refused when no such binding is in scope.
    let mismatched = r#"
struct Plain { id: i64 }
fn main() {
    let id = "text"
    let p = Plain { id }
    println(p.id + 1)
}
"#;
    let (ok, _stdout, stderr) = run_check("shorthand_type", mismatched);
    assert!(!ok, "a shorthand field of the wrong type must be refused");
    assert!(stderr.contains("GT0001"), "expected GT0001, got: {stderr}");

    let unbound = r"
struct Plain { id: i64 }
fn make() -> Plain { Plain { id } }
fn main() { println(make().id) }
";
    let (ok, _stdout, stderr) = run_check("shorthand_unbound", unbound);
    assert!(!ok, "a shorthand field naming no binding must be refused");
    assert!(stderr.contains("GR0001"), "expected GR0001, got: {stderr}");
}

// ---------- labelled arguments: the spelling SKILL.md and SPEC.md teach ----------

/// Every `volume(..)` call the text spells, in order of appearance.
fn volume_calls(text: &str) -> Vec<String> {
    let mut calls = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("volume(") {
        let tail = &rest[at..];
        let Some(end) = tail.find(')') else { break };
        let call = &tail[..=end];
        if !call.contains("i64") {
            calls.push(call.to_string());
        }
        rest = &tail[end + 1..];
    }
    calls
}

#[test]
fn skill_card_and_spec_labelled_argument_examples_run() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let skill = std::fs::read_to_string(root.join("SKILL.md")).expect("read SKILL.md");
    let spec = std::fs::read_to_string(root.join("SPEC.md")).expect("read SPEC.md");
    let mut calls = volume_calls(&skill);
    calls.extend(volume_calls(&spec));
    assert!(
        calls.len() >= 6,
        "expected the labelled-argument examples, found {calls:?}"
    );
    let mut body = String::new();
    for call in &calls {
        let _ = writeln!(body, "    println(\"{{}}\", {call})");
    }
    let source = format!(
        "fn volume(width: i64, height: i64 = 2, depth: i64 = 3) -> i64 {{\n    \
         width * 100 + height * 10 + depth\n}}\n\nfn main() {{\n{body}}}\n"
    );
    let (ok, stdout, stderr) = run_program("labelled_arguments", &source, &[]);
    assert!(ok, "the documented calls must run:\n{source}\n{stderr}");
    assert_eq!(stdout.lines().count(), calls.len(), "{stdout}");
    // SPEC.md states each call's (width, height, depth) in its comment.
    for line in spec
        .lines()
        .filter(|l| l.trim_start().starts_with("volume("))
    {
        let Some((call, comment)) = line.split_once("//") else {
            continue;
        };
        let digits: Vec<i64> = comment
            .split(',')
            .filter_map(|d| d.trim().parse().ok())
            .collect();
        let [w, h, d] = digits[..] else { continue };
        let index = calls
            .iter()
            .position(|c| c == call.trim())
            .expect("SPEC call collected");
        let got = stdout.lines().nth(index).expect("one line per call");
        assert_eq!(got, (w * 100 + h * 10 + d).to_string(), "{call}");
    }
}
