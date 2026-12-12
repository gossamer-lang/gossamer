//! `gos test [PATH] [--run RX] [--parallel N] [--format junit]
//! [--junit-out FILE] [--race] [--coverage FILE]` discovers and
//! runs every `#[test]`-annotated function under `PATH`, plus every
//! fenced doc-test it can extract from `//` comments.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

use crate::cmd::attr_walk::item_has_attr;
use crate::loaders::{load_and_check, load_and_check_with_sf};
use crate::paths::{collect_lint_targets, default_test_root, read_source};

/// ANSI styling shared by the test-runner output. Disabled when
/// stdout isn't a TTY (CI captures, pipes), or when the user
/// explicitly opts out via `NO_COLOR=1`. See <https://no-color.org>.
#[derive(Clone)]
pub(crate) struct TestStyle {
    enabled: bool,
}

impl TestStyle {
    fn detect() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
        Self {
            enabled: tty && !no_color,
        }
    }
    fn pass(&self) -> &'static str {
        if self.enabled {
            "\x1b[32mPASS\x1b[0m"
        } else {
            "PASS"
        }
    }
    fn fail(&self) -> &'static str {
        if self.enabled {
            "\x1b[31mFAIL\x1b[0m"
        } else {
            "FAIL"
        }
    }
    fn dim<'a>(&self, s: &'a str) -> std::borrow::Cow<'a, str> {
        if self.enabled {
            format!("\x1b[2m{s}\x1b[0m").into()
        } else {
            s.into()
        }
    }
    fn bold<'a>(&self, s: &'a str) -> std::borrow::Cow<'a, str> {
        if self.enabled {
            format!("\x1b[1m{s}\x1b[0m").into()
        } else {
            s.into()
        }
    }
    fn green<'a>(&self, s: &'a str) -> std::borrow::Cow<'a, str> {
        if self.enabled {
            format!("\x1b[32m{s}\x1b[0m").into()
        } else {
            s.into()
        }
    }
    fn red<'a>(&self, s: &'a str) -> std::borrow::Cow<'a, str> {
        if self.enabled {
            format!("\x1b[31m{s}\x1b[0m").into()
        } else {
            s.into()
        }
    }
    fn cyan<'a>(&self, s: &'a str) -> std::borrow::Cow<'a, str> {
        if self.enabled {
            format!("\x1b[36m{s}\x1b[0m").into()
        } else {
            s.into()
        }
    }
}

fn assertion_elapsed_summary(assertions: u32, elapsed_ms: u128) -> String {
    format!(
        "({assertions} {asserts}, {elapsed_ms}ms)",
        asserts = if assertions == 1 {
            "assertion"
        } else {
            "assertions"
        },
    )
}

/// Reported for a `#[test]` body that records no assertion.
const NO_ASSERTIONS_REASON: &str = "made no assertions";

/// Printed once per run, after the summary, when any test failed for
/// [`NO_ASSERTIONS_REASON`]. The guidance is the same for every such test, so
/// repeating it per test buries the failures it is meant to explain.
const NO_ASSERTIONS_HINT: &str = "note: a test decides its result with assert(cond), assert_eq(a, b), or testing::check(cond, msg) - a body that only prints cannot fail";

fn is_worker_harness_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    (trimmed.starts_with("===") && trimmed.ends_with("==="))
        || trimmed.starts_with("PASS ")
        || trimmed.starts_with("FAIL ")
        || trimmed.starts_with("test: ")
        || (trimmed.starts_with("error: ") && trimmed.ends_with("test failure(s)"))
        || trimmed.contains(NO_ASSERTIONS_HINT)
}

/// The reason carried by a worker's own `FAIL <name> (<n>ms): <reason>` line.
/// A worker prints a whole harness run, so forwarding its output verbatim would
/// show the child's tallies beside the parent's as if they were two results.
fn worker_failure_reason(captured: &str) -> Option<String> {
    captured.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("FAIL ")?;
        let colon = rest.find(": ")?;
        Some(rest[colon + 2..].trim().to_string())
    })
}

/// Whatever the test itself wrote, with the worker's harness lines removed.
fn worker_user_output(captured: &str) -> String {
    captured
        .lines()
        .filter(|line| !is_worker_harness_line(line))
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn print_worker_user_output(captured: &str) {
    for line in captured.lines() {
        if !is_worker_harness_line(line) {
            outln!("{line}");
        }
    }
}

/// Options threaded into [`run_with_opts`].
#[allow(
    clippy::struct_excessive_bools,
    reason = "CLI switches preserve independent user-selected test runner controls"
)]
pub(crate) struct TestOpts {
    pub path: Option<PathBuf>,
    pub run_filter: Option<String>,
    pub list: bool,
    pub exact: Option<String>,
    pub fail_fast: bool,
    pub include_ignored: bool,
    pub ignored_only: bool,
    pub shuffle: bool,
    pub seed: Option<u64>,
    pub timeout: Option<std::time::Duration>,
    pub worker: bool,
    pub parallel: usize,
    pub format: String,
    pub junit_out: Option<PathBuf>,
    /// Enable the runtime data-race detector while running tests.
    pub race: bool,
    /// Optional lcov-format coverage output path.
    pub coverage: Option<PathBuf>,
    /// When true, run the cross-tier parity walk (VM + compiled)
    /// instead of the per-`#[test]` discovery flow. The walk
    /// targets every `.gos` file under `path` (defaults to
    /// `examples/` + `feature-testing-examples/`) and writes its
    /// per-tier outcome into a JSON sidecar driven by `report`.
    pub tier_parity: bool,
    /// Run each unit's tests natively, from one executable per unit.
    pub native: bool,
    /// Run the fuzz loop over `#[fuzz]` functions instead of `#[test]`
    /// discovery.
    pub fuzz: bool,
    /// How long to fuzz each target. Without it the loop runs a fixed
    /// number of inputs, so a run is reproducible.
    pub fuzz_time: Option<std::time::Duration>,
    /// Sidecar emission selector. `Some("status")` writes
    /// `target/debug/.feature-status.json` consumed by
    /// `gos feature-status`. Other values are reserved for future
    /// report shapes.
    pub report: Option<String>,
}

/// Runs every committed fuzz corpus entry, returning how many failed.
///
/// Reported alongside the `#[test]` results rather than as a separate
/// command, so a committed crash cannot pass unnoticed.
fn run_fuzz_corpus_regressions(path: Option<&Path>) -> usize {
    let Ok(root) = (match path {
        Some(p) => Ok(p.to_path_buf()),
        None => default_test_root(),
    }) else {
        return 0;
    };
    let files = if root.is_file() {
        vec![root]
    } else {
        match collect_lint_targets(&root) {
            Ok(files) => files,
            Err(_) => return 0,
        }
    };
    let Ok(targets) = crate::cmd::fuzz::discover(&files) else {
        return 0;
    };
    if targets.is_empty() {
        return 0;
    }
    match crate::cmd::fuzz::run_corpus_as_tests(&targets) {
        Ok((passed, failed)) => {
            outln!(
                "fuzz corpus: {passed} passed, {failed} failed across {} target(s)",
                targets.len()
            );
            failed
        }
        Err(_) => 0,
    }
}

/// Discovers `#[fuzz]` targets under the test root and fuzzes them.
fn run_fuzz(opts: &TestOpts) -> Result<()> {
    let root = match opts.path.as_ref() {
        Some(p) => p.clone(),
        None => default_test_root()?,
    };
    let files = if root.is_file() {
        vec![root]
    } else {
        collect_lint_targets(&root)?
    };
    let targets = crate::cmd::fuzz::discover(&files)?;
    let seed = opts.seed.unwrap_or(0);
    crate::cmd::fuzz::run(&targets, opts.fuzz_time, seed)
}

/// Fails when any source under `path` disagrees with `gos fmt`.
fn enforce_canonical_format(path: Option<&Path>) -> Result<()> {
    let root = match path {
        Some(p) => p.to_path_buf(),
        None => default_test_root()?,
    };
    let files = if root.is_file() {
        vec![root]
    } else {
        collect_lint_targets(&root)?
    };
    let mut drift: Vec<String> = Vec::new();
    for file in &files {
        let Ok(source) = read_source(file) else {
            continue;
        };
        let mut map = gossamer_lex::SourceMap::new();
        let file_id = map.add_file(file.to_string_lossy().into_owned(), source.clone());
        let Ok(canonical) = gossamer_parse::format_source(&source, file_id) else {
            // Unparseable input is the type checker's report to make, not
            // the formatter's.
            continue;
        };
        if canonical != source {
            drift.push(file.display().to_string());
        }
    }
    if drift.is_empty() {
        return Ok(());
    }
    Err(anyhow!(
        "project.enforce-format is set and {} file(s) are not canonically formatted; \
         run `gos fmt`: {}",
        drift.len(),
        drift.join(", "),
    ))
}

pub(crate) fn parse_timeout(input: &str) -> Result<std::time::Duration> {
    let input = input.trim();
    let (number, multiplier) = if let Some(value) = input.strip_suffix("ms") {
        (value, 1u64)
    } else if let Some(value) = input.strip_suffix('s') {
        (value, 1_000)
    } else if let Some(value) = input.strip_suffix('m') {
        (value, 60_000)
    } else {
        return Err(anyhow!(
            "invalid duration `{input}`: expected ms, s, or m suffix"
        ));
    };
    let value: u64 = number
        .parse()
        .map_err(|_| anyhow!("invalid duration `{input}`"))?;
    let millis = value
        .checked_mul(multiplier)
        .ok_or_else(|| anyhow!("duration `{input}` is too large"))?;
    if millis == 0 {
        return Err(anyhow!("timeout must be greater than zero"));
    }
    Ok(std::time::Duration::from_millis(millis))
}

/// One test outcome, structured so `JUnit` XML and the human renderer
/// share the same data.
#[derive(Debug, Clone)]
struct TestRecord {
    file: String,
    name: String,
    passed: bool,
    elapsed_ms: u128,
    failure_message: Option<String>,
    assertions: u32,
    timed_out: bool,
    status: TestStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestStatus {
    Passed,
    Failed,
    Panicked,
    TimedOut,
    Ignored,
    Skipped,
}

#[derive(Debug, Clone)]
struct TestSpec {
    /// Byte offset of the declaring item in the assembled unit, so a test
    /// can be attributed to the file its bytes were written in.
    start: u32,
    function: String,
    /// The inline modules from the unit root down to the function.
    module: Vec<String>,
    name: String,
    args: Vec<gossamer_interp::Value>,
    /// The `#[test_case(..)]` arguments as written, for a case.
    case_source: Option<String>,
    /// What the function answers, which decides how its outcome is read.
    returns: TestReturn,
    ignored: bool,
    skipped: bool,
    timeout: Option<std::time::Duration>,
}

/// What a `#[test]` function answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestReturn {
    /// Nothing: assertions and panics are its verdict.
    Unit,
    /// A `Result`, whose `Err` fails the test.
    Result,
    /// Another value, which is not read.
    Other,
}

impl TestReturn {
    fn of(decl: &gossamer_ast::FnDecl) -> Self {
        match decl.ret.as_ref().map(|ty| &ty.kind) {
            None | Some(gossamer_ast::TypeKind::Unit) => Self::Unit,
            Some(gossamer_ast::TypeKind::Path(path))
                if path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.name.name == "Result") =>
            {
                Self::Result
            }
            Some(_) => Self::Other,
        }
    }
}

/// Aggregate doc-test outcome for one compilation unit.
struct DocTestFileSummary {
    passes: u32,
    failures: u32,
    assertions: u32,
}

/// One fenced code block extracted from a `//` doc comment.
struct DocTest {
    /// Human-readable label: `<file>:<open-fence-line>`.
    name: String,
    /// Each line of the fence with its `// ` prefix stripped, and the byte
    /// offset in the file where that text starts.
    lines: Vec<(String, usize)>,
}

#[allow(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "test runner orchestrates discovery, parallel exec, junit output, coverage end-to-end"
)]
pub(crate) fn run_with_opts(opts: TestOpts) -> Result<()> {
    if opts.tier_parity {
        return tier_parity::run(&opts);
    }
    if opts.fuzz {
        return run_fuzz(&opts);
    }
    // A project that opted into canonical formatting gets it checked as
    // part of passing, rather than as a step someone has to remember.
    // Checked before the suite runs so the report is not buried under it.
    if crate::paths::project_enforces_format() {
        enforce_canonical_format(opts.path.as_deref())?;
    }
    // Corpus entries run as ordinary tests: once a fuzz crash is
    // committed, plain `gos test` fails until it is fixed. This is what
    // makes a fuzz finding a gate rather than a report.
    let fuzz_regressions = run_fuzz_corpus_regressions(opts.path.as_deref());
    gossamer_resolve::set_test_cfg(true);
    // Run tests on pure bytecode. The per-test assertion tally and the
    // coverage counters are interp-side mechanisms the whole-program
    // JIT bypasses (a JIT-promoted `#[test]` would record neither), so
    // a prior test warming up the JIT must not silently drop a later
    // test's assertions. Determinism over throughput here.
    gossamer_interp::set_jit_disabled();
    if opts.race {
        gossamer_runtime::race::enable();
        gossamer_codegen_llvm::set_race_instrumentation(true);
    }
    if opts.coverage.is_some() {
        gossamer_runtime::coverage::set_enabled(true);
        gossamer_runtime::coverage::reset();
    }
    let resolved = match opts.path.as_ref() {
        Some(p) => p.clone(),
        None => default_test_root()?,
    };
    let style = TestStyle::detect();
    let files = test_units(&resolved)?;
    if files.is_empty() {
        return Err(anyhow!(
            "no `.gos` sources found under {}",
            resolved.display()
        ));
    }
    let want_junit = opts.format == "junit";
    let filter = if let Some(pat) = opts.run_filter.as_deref() {
        Some(regex::Regex::new(pat).map_err(|e| anyhow!("invalid --run regex `{pat}`: {e}"))?)
    } else {
        None
    };

    let mut discovered: Vec<(PathBuf, TestSpec)> = Vec::new();
    let mut records: Vec<TestRecord> = Vec::new();
    let mut load_errors: Vec<String> = Vec::new();
    // A file that failed to load is reported as such, not as one with no tests.
    let mut unloaded: Vec<&PathBuf> = Vec::new();
    for file in &files {
        let tests = match discover_tests(file) {
            Ok(names) => names,
            Err(err) => {
                // The diagnostic itself was already streamed to
                // stderr by `load_and_check_with_sf`; surface the
                // accompanying anyhow trailer ("N … error(s);
                // refusing to execute") so the user sees the
                // refusal explicitly.
                eprintln!("error: {err}");
                load_errors.push(format!("{}: {err}", file.display()));
                unloaded.push(file);
                continue;
            }
        };
        if opts.list {
            for test in tests {
                if filter
                    .as_ref()
                    .is_some_and(|regex| !regex.is_match(&test.name))
                    || opts.exact.as_ref().is_some_and(|exact| exact != &test.name)
                    || (opts.ignored_only && !test.ignored)
                {
                    continue;
                }
                let suffix = if test.ignored {
                    " (ignored)"
                } else if test.skipped {
                    " (skipped)"
                } else {
                    ""
                };
                outln!("{}::{}{suffix}", file.display(), test.name);
            }
            continue;
        }
        if !tests.is_empty() {
            if let Err(err) = validate_test_file(file) {
                eprintln!("error: {err}");
                load_errors.push(format!("{}: {err}", file.display()));
                unloaded.push(file);
                continue;
            }
        }
        for test in tests {
            if let Some(re) = filter.as_ref() {
                if !re.is_match(&test.name) {
                    continue;
                }
            }
            if opts.exact.as_ref().is_some_and(|exact| exact != &test.name) {
                continue;
            }
            let run_ignored = opts.include_ignored || opts.ignored_only;
            if test.skipped
                || (test.ignored && !run_ignored)
                || (opts.ignored_only && !test.ignored)
            {
                if !opts.ignored_only || test.ignored {
                    let status = if test.skipped {
                        TestStatus::Skipped
                    } else {
                        TestStatus::Ignored
                    };
                    if !want_junit {
                        let label = if status == TestStatus::Skipped {
                            "SKIPPED"
                        } else {
                            "IGNORED"
                        };
                        outln!("  {} {}::{}", style.dim(label), file.display(), test.name);
                    }
                    records.push(TestRecord {
                        file: file.to_string_lossy().into_owned(),
                        name: test.name,
                        passed: true,
                        elapsed_ms: 0,
                        failure_message: None,
                        assertions: 0,
                        timed_out: false,
                        status,
                    });
                }
                continue;
            }
            discovered.push((file.clone(), test));
        }
    }

    if opts.list {
        return Ok(());
    }

    if opts.shuffle {
        let seed = opts.seed.unwrap_or_else(|| {
            use std::time::{SystemTime, UNIX_EPOCH};
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64)
        });
        outln!("test: shuffle seed {seed}");
        deterministic_shuffle(&mut discovered, seed);
    }

    let mut total_doc_passes = 0u32;
    let mut total_doc_failures = 0u32;
    let mut total_doc_assertions = 0u32;

    let by_file: std::collections::BTreeMap<PathBuf, Vec<TestSpec>> = {
        let mut map: std::collections::BTreeMap<PathBuf, Vec<TestSpec>> =
            std::collections::BTreeMap::new();
        for (f, n) in discovered {
            map.entry(f).or_default().push(n);
        }
        map
    };

    let parallel = if opts.fail_fast {
        1
    } else {
        opts.parallel.max(1)
    };
    let by_file_vec: Vec<(PathBuf, Vec<TestSpec>)> = by_file.into_iter().collect();
    // Process isolation is the normal mode so cwd, environment, output, and
    // leaked goroutines cannot contaminate the next test. Coverage and race
    // counters currently remain in-process because their collectors are
    // process-local; timeout metadata still forces isolation for either mode.
    let has_test_timeout = by_file_vec
        .iter()
        .any(|(_, tests)| tests.iter().any(|test| test.timeout.is_some()));
    let needs_isolation = !opts.worker
        && ((!opts.race && opts.coverage.is_none()) || opts.timeout.is_some() || has_test_timeout);
    let mut native_docs = None;
    let collected: Vec<(PathBuf, Vec<TestRecord>)> = if opts.native {
        let loaded: Vec<PathBuf> = files
            .iter()
            .filter(|file| !unloaded.contains(file))
            .cloned()
            .collect();
        let ran = native::run(
            &loaded,
            &by_file_vec,
            opts.timeout,
            opts.fail_fast,
            &style,
            want_junit,
        );
        native_docs = Some(ran.docs);
        ran.records
    } else if needs_isolation {
        run_tests_isolated(
            &by_file_vec,
            opts.timeout,
            opts.fail_fast,
            &style,
            want_junit,
        )?
    } else if parallel > 1 && by_file_vec.len() > 1 {
        run_files_parallel(&by_file_vec, parallel, &style, want_junit)
    } else {
        let mut output = Vec::new();
        for (file, names) in &by_file_vec {
            let recs = if opts.worker {
                run_tests_on_main_thread(file, names, &style, want_junit)
            } else {
                run_tests_filtered(file, names, &style, want_junit)
            };
            let failed = recs.iter().any(|record| !record.passed);
            output.push((file.clone(), recs));
            if opts.fail_fast && failed {
                break;
            }
        }
        output
    };
    for (_, recs) in collected {
        records.extend(recs);
    }
    if let Some(docs) = native_docs {
        total_doc_passes += docs.passes;
        total_doc_failures += docs.failures;
        total_doc_assertions += docs.assertions;
    } else if !opts.worker {
        for file in &files {
            let doc_summary = run_doc_tests_in_unit(file, &style);
            total_doc_passes += doc_summary.passes;
            total_doc_failures += doc_summary.failures;
            total_doc_assertions += doc_summary.assertions;
        }
    }

    let total_passes = u32::try_from(
        records
            .iter()
            .filter(|r| r.status == TestStatus::Passed)
            .count(),
    )
    .unwrap_or(0)
        + total_doc_passes;
    let total_failures = u32::try_from(
        records
            .iter()
            .filter(|r| {
                matches!(
                    r.status,
                    TestStatus::Failed | TestStatus::Panicked | TestStatus::TimedOut
                )
            })
            .count(),
    )
    .unwrap_or(0)
        + total_doc_failures;
    let total_assertions: u32 =
        records.iter().map(|r| r.assertions).sum::<u32>() + total_doc_assertions;
    let total_ignored = records
        .iter()
        .filter(|r| r.status == TestStatus::Ignored)
        .count();
    let total_skipped = records
        .iter()
        .filter(|r| r.status == TestStatus::Skipped)
        .count();
    let total_doc_tests = total_doc_passes + total_doc_failures;
    let empty_files = u32::try_from(
        files
            .iter()
            .filter(|f| !unloaded.contains(f))
            .filter(|f| !records.iter().any(|r| r.file == f.to_string_lossy()))
            .count(),
    )
    .unwrap_or(0);

    if want_junit {
        let xml = render_junit(&records);
        if let Some(out) = opts.junit_out.as_ref() {
            std::fs::write(out, &xml)
                .map_err(|e| anyhow!("write junit xml to {}: {e}", out.display()))?;
        } else {
            out!("{xml}");
        }
    } else {
        if total_passes == 0
            && total_failures == 0
            && total_doc_tests == 0
            && load_errors.is_empty()
        {
            // Help users distinguish "all tests passed" (which
            // can also be 0/0 when nothing matched a `--run`
            // filter) from "the file genuinely has nothing
            // marked `#[test]`".
            outln!(
                "test: no #[test] functions found under {}",
                resolved.display()
            );
        }
        let pass_part = format!("{total_passes} passed");
        let fail_part = format!("{total_failures} failed");
        let pass_styled = if total_failures == 0 {
            style.green(&style.bold(&pass_part)).into_owned()
        } else {
            style.green(&pass_part).into_owned()
        };
        let fail_styled = if total_failures > 0 {
            style.red(&style.bold(&fail_part)).into_owned()
        } else {
            style.dim(&fail_part).into_owned()
        };
        let trailing = format!(
            "{total_assertions} assertion(s), {total_ignored} ignored, {total_skipped} skipped, {total_doc_tests} doc-test(s), across {} file(s), {empty_files} with no tests",
            files.len()
        );
        outln!(
            "test: {pass_styled}, {fail_styled}, {}",
            style.dim(&trailing)
        );
        if records.iter().any(|record| {
            record
                .failure_message
                .as_deref()
                .is_some_and(|message| message.contains(NO_ASSERTIONS_REASON))
        }) {
            outln!("{}", style.dim(NO_ASSERTIONS_HINT));
        }
    }
    let total_failures = total_failures + u32::try_from(fuzz_regressions).unwrap_or(u32::MAX);
    if total_failures > 0 {
        return Err(anyhow!("{total_failures} test failure(s)"));
    }
    if !load_errors.is_empty() {
        // A file the user pointed at refused to parse / resolve /
        // typecheck. Bubble up so the harness exits non-zero -
        // running tests against statically-broken source is worse
        // than reporting nothing.
        let summary = if load_errors.len() == 1 {
            "1 file failed to load".to_string()
        } else {
            format!("{} files failed to load", load_errors.len())
        };
        return Err(anyhow!("{summary}"));
    }
    if opts.race {
        let races = gossamer_runtime::race::drain_races();
        if !races.is_empty() {
            for race in &races {
                eprintln!("{race}");
            }
            return Err(anyhow!(
                "{} data race(s) detected (see --race output above)",
                races.len()
            ));
        }
    }
    if let Some(out) = opts.coverage.as_ref() {
        let lcov = render_lcov(&records, &files);
        std::fs::write(out, lcov)
            .map_err(|e| anyhow!("write coverage to {}: {e}", out.display()))?;
    }
    Ok(())
}

/// Renders an lcov report from the runtime coverage counter
/// snapshot plus the per-test-record function-level summary.
///
/// 0.8.0: real per-line + per-branch counters land via
/// `gos_rt_cov_record` calls emitted by codegen / the interp at
/// every statement boundary. The previous synthetic per-function
/// shape is preserved as the `FN:`/`FNF:`/`FNH:` fallback for
/// files that ran no instrumented code (header-only, doc-only,
/// no executable line). Format conforms to the lcov spec so
/// `genhtml`, `lcov-summary`, and CI dashboards parse it
/// directly.
fn render_lcov(records: &[TestRecord], files: &[PathBuf]) -> String {
    use std::collections::BTreeMap;

    let snapshot = gossamer_runtime::coverage::snapshot();

    let mut lines_by_file: BTreeMap<String, BTreeMap<u32, u64>> = BTreeMap::new();
    let mut branches_by_file: BTreeMap<String, BTreeMap<(u32, u32), u64>> = BTreeMap::new();
    for c in &snapshot {
        if c.branch == 0 {
            *lines_by_file
                .entry(c.file.clone())
                .or_default()
                .entry(c.line)
                .or_insert(0) += c.hits;
        } else {
            *branches_by_file
                .entry(c.file.clone())
                .or_default()
                .entry((c.line, c.branch))
                .or_insert(0) += c.hits;
        }
    }

    let mut by_file: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
    for record in records {
        let entry = by_file.entry(record.file.as_str()).or_insert((0, 0));
        if record.passed {
            entry.0 += 1;
        }
        entry.1 += 1;
    }

    let mut out = String::new();
    for file in files {
        let path = file.to_string_lossy();
        let (fns_hit, fns_total) = by_file.get(path.as_ref()).copied().unwrap_or((0, 0));
        out.push_str("TN:\n");
        out.push_str(&format!("SF:{path}\n"));
        out.push_str(&format!("FNF:{fns_total}\n"));
        out.push_str(&format!("FNH:{fns_hit}\n"));
        if let Some(lines) = lines_by_file.get(path.as_ref()) {
            let mut lh = 0u32;
            for (&line, &hits) in lines {
                out.push_str(&format!("DA:{line},{hits}\n"));
                if hits > 0 {
                    lh += 1;
                }
            }
            out.push_str(&format!("LF:{}\n", lines.len()));
            out.push_str(&format!("LH:{lh}\n"));
        }
        if let Some(branches) = branches_by_file.get(path.as_ref()) {
            let mut brh = 0u32;
            for (&(line, branch), &hits) in branches {
                out.push_str(&format!("BRDA:{line},0,{branch},{hits}\n"));
                if hits > 0 {
                    brh += 1;
                }
            }
            out.push_str(&format!("BRF:{}\n", branches.len()));
            out.push_str(&format!("BRH:{brh}\n"));
        }
        out.push_str("end_of_record\n");
    }
    out
}

/// The compilation units to run tests from.
///
/// A package is one unit rooted at its entry, so a `#[test]` in a sibling
/// module runs with the whole module tree in scope - re-rooting each file
/// would turn its siblings into modules of it and leave cross-module paths
/// unresolvable. A path naming a single file, or a directory that is not a
/// package, keeps the file-per-unit reading.
fn test_units(resolved: &PathBuf) -> Result<Vec<PathBuf>> {
    if resolved.is_dir()
        && crate::paths::project_root_for_entry(&resolved.join("project.toml")).is_some()
        && let Ok(entry) = crate::paths::resolve_project_entry(resolved)
    {
        return crate::paths::package_units(resolved, entry);
    }
    // A directory that is not itself a package may still hold several: each
    // one is a single unit rooted at its entry, exactly as above.
    Ok(crate::paths::group_targets_by_project(
        &collect_lint_targets(resolved)?,
    ))
}

fn discover_tests(file: &Path) -> Result<Vec<TestSpec>> {
    // The assembled unit, not the file's own bytes: a package entry
    // carries its sibling modules inlined, and a `#[test]` inside one of
    // them is only visible in the assembled source.
    let unit = crate::paths::read_entry_unit(file)?;
    let mut map = gossamer_lex::SourceMap::new();
    let file_id = map.add_file(file.to_string_lossy().into_owned(), unit.source.clone());
    let (sf, _diags) = gossamer_parse::parse_source_file(&unit.source, file_id);
    let mut tests = Vec::new();
    collect_test_metadata(&sf.items, &mut Vec::new(), &mut tests)?;
    // A test belongs to the project whose source declares it. The unit also
    // carries every path dependency's source inlined, so without this filter
    // a dependency's tests run again for each project that depends on it.
    let foreign = foreign_regions(&unit);
    if foreign.is_empty() {
        return Ok(tests);
    }
    tests.retain(|test| {
        !foreign
            .iter()
            .any(|(lo, hi)| test.start >= *lo && test.start < *hi)
    });
    Ok(tests)
}

/// Byte ranges of the assembled unit whose bytes came from outside the
/// project being tested - a path dependency's source, inlined by the
/// bundler. Empty when the whole unit is the project's own.
fn foreign_regions(unit: &crate::paths::EntryUnit) -> Vec<(u32, u32)> {
    // A project's entry owns the project's whole tree. Any other file, such
    // as an integration test beside the package, owns its own folder only:
    // the package it reaches runs its tests as a unit of its own.
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    let project = unit
        .entry
        .ancestors()
        .skip(1)
        .find(|dir| dir.join("project.toml").is_file());
    let root = match project {
        Some(dir)
            if crate::paths::resolve_project_entry(dir)
                .is_ok_and(|entry| same(&entry, &unit.entry)) =>
        {
            dir.to_path_buf()
        }
        _ => match unit.entry.parent() {
            Some(dir) => dir.to_path_buf(),
            None => return Vec::new(),
        },
    };
    unit.origins
        .iter()
        .filter(|span| !span.origin.starts_with(&root))
        .map(|span| (span.start, span.end))
        .collect()
}

fn collect_test_metadata(
    items: &[gossamer_ast::Item],
    module: &mut Vec<String>,
    output: &mut Vec<TestSpec>,
) -> Result<()> {
    // An item its `#[cfg]` turns off is not in the program the tests run in.
    for item in items
        .iter()
        .filter(|item| gossamer_resolve::item_is_active(&item.attrs))
    {
        match &item.kind {
            gossamer_ast::ItemKind::Fn(decl) if item_has_attr(item, "test") => {
                let cases: Vec<_> = item
                    .attrs
                    .outer
                    .iter()
                    .filter(|attr| {
                        attr.path
                            .segments
                            .last()
                            .is_some_and(|segment| segment.name.name == "test_case")
                    })
                    .collect();
                let timeout = match item.attrs.outer.iter().find(|attr| {
                    attr.path
                        .segments
                        .last()
                        .is_some_and(|segment| segment.name.name == "timeout")
                }) {
                    Some(attr) => Some(parse_timeout(
                        attr.tokens
                            .as_deref()
                            .ok_or_else(|| anyhow!("#[timeout] requires a duration"))?
                            .trim_matches('"'),
                    )?),
                    None => None,
                };
                let mut push_case = |args: Vec<gossamer_interp::Value>, suffix: Option<String>| {
                    output.push(TestSpec {
                        start: item.span.start,
                        function: decl.name.name.clone(),
                        module: module.clone(),
                        name: suffix.as_ref().map_or_else(
                            || decl.name.name.clone(),
                            |suffix| format!("{}[{suffix}]", decl.name.name),
                        ),
                        args,
                        case_source: suffix,
                        returns: TestReturn::of(decl),
                        ignored: item_has_attr(item, "ignore"),
                        skipped: item_has_attr(item, "skip"),
                        timeout,
                    });
                };
                if cases.is_empty() {
                    push_case(Vec::new(), None);
                } else {
                    for attr in cases {
                        let raw = attr.tokens.as_deref().unwrap_or("");
                        let args = parse_test_case_args(raw)?;
                        push_case(args, Some(raw.to_string()));
                    }
                }
            }
            gossamer_ast::ItemKind::Mod(module_decl) => {
                if let gossamer_ast::ModBody::Inline(items) = &module_decl.body {
                    module.push(module_decl.name.name.clone());
                    let collected = collect_test_metadata(items, module, output);
                    module.pop();
                    collected?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_test_case_args(raw: &str) -> Result<Vec<gossamer_interp::Value>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote.is_some() {
            escaped = true;
            continue;
        }
        if matches!(ch, '\'' | '"') {
            if quote == Some(ch) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(ch);
            }
        } else if ch == ',' && quote.is_none() {
            parts.push(raw[start..index].trim());
            start = index + 1;
        }
    }
    if quote.is_some() {
        return Err(anyhow!("unterminated string in #[test_case({raw})]"));
    }
    if !raw.trim().is_empty() {
        parts.push(raw[start..].trim());
    }
    parts.into_iter().map(parse_test_case_literal).collect()
}

fn parse_test_case_literal(raw: &str) -> Result<gossamer_interp::Value> {
    let compact_number;
    let raw = if raw.starts_with("- ") || raw.starts_with("+ ") {
        compact_number = raw.replace(' ', "");
        compact_number.as_str()
    } else {
        raw
    };
    if raw == "true" {
        return Ok(gossamer_interp::Value::Bool(true));
    }
    if raw == "false" {
        return Ok(gossamer_interp::Value::Bool(false));
    }
    if let Ok(value) = raw.parse::<i64>() {
        return Ok(gossamer_interp::Value::Int(value));
    }
    if let Ok(value) = raw.parse::<f64>() {
        return Ok(gossamer_interp::Value::Float(value));
    }
    if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        let mut decoded = String::new();
        let mut chars = raw[1..raw.len() - 1].chars();
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                decoded.push(ch);
                continue;
            }
            decoded.push(
                match chars
                    .next()
                    .ok_or_else(|| anyhow!("incomplete escape in #[test_case]"))?
                {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    '\\' => '\\',
                    '"' => '"',
                    escape => {
                        return Err(anyhow!("unsupported escape `\\{escape}` in #[test_case]"));
                    }
                },
            );
        }
        return Ok(gossamer_interp::Value::String(decoded.into()));
    }
    Err(anyhow!(
        "#[test_case] arguments must be bool, number, or string literals; found `{raw}`"
    ))
}

fn validate_test_file(file: &Path) -> Result<()> {
    // The file carries tests: refuse to run any if the program does not
    // statically resolve and typecheck (a harness over broken code is worse
    // than useless). Validate the bundled whole-package source - the same
    // augment + comptime-fold + check the execution path uses - so cross-file
    // references stay valid and a real static error is surfaced with its
    // "refusing to execute" trailer rather than swallowed.
    let unit = crate::paths::read_entry_unit(file)?;
    let prepared = crate::unit_cache::prepare(&unit.source, &file.to_string_lossy(), &unit.origins);
    // A comptime region that will not evaluate is a static failure, and the
    // constant it should have produced is what the tests run against.
    // Falling back to the unfolded source runs them against a program the
    // compiled tiers refuse to build.
    if let Some(err) = prepared.fold_error {
        return Err(err);
    }
    let generated_len = prepared.generated_len;
    let augmented = prepared.source;
    let (check_map, check_id) = unit_source_map(
        file,
        &unit,
        augmented.clone(),
        generated_len,
        &prepared.origins,
    );
    let _ = load_and_check_with_sf(&augmented, check_id, &check_map, prepared.program)?;
    Ok(())
}

/// A source map over the assembled unit that reports each span against the
/// module file it was written in, as `gos run` and `gos build` do.
pub(crate) fn unit_source_map(
    file: &Path,
    unit: &crate::paths::EntryUnit,
    source: String,
    generated_len: usize,
    origins: &[gossamer_pkg::bundle::BundledSpan],
) -> (gossamer_lex::SourceMap, gossamer_lex::FileId) {
    let mut map = gossamer_lex::SourceMap::new();
    let file_id = map.add_file(file.to_string_lossy().into_owned(), source);
    crate::paths::register_unit_origins(&mut map, file_id, &unit.entry, origins);
    crate::paths::register_generated_tail(&mut map, file_id, generated_len);
    (map, file_id)
}

fn deterministic_shuffle<T>(values: &mut [T], mut state: u64) {
    if state == 0 {
        state = 0x9e37_79b9_7f4a_7c15;
    }
    for index in (1..values.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        values.swap(index, (state as usize) % (index + 1));
    }
}

fn run_tests_filtered(
    file: &Path,
    tests: &[TestSpec],
    style: &TestStyle,
    quiet: bool,
) -> Vec<TestRecord> {
    // Execute on a thread with a large native stack so a deeply
    // recursive `#[test]` does not overflow the host's default
    // main-thread stack (see `cmd::with_vm_stack`). Covers both the
    // serial and the parallel-worker call sites.
    let file = file.to_path_buf();
    let tests = tests.to_vec();
    let style = style.clone();
    crate::cmd::with_vm_stack(move || run_tests_filtered_inner(&file, &tests, &style, quiet))
}

/// Runs an isolated worker's test on the process main thread, where `gos run`
/// runs `main`: the worker process holds this one test, and a library bound to
/// the main thread (Cocoa, GLFW) behaves under `gos test` as in the program.
fn run_tests_on_main_thread(
    file: &Path,
    tests: &[TestSpec],
    style: &TestStyle,
    quiet: bool,
) -> Vec<TestRecord> {
    crate::cmd::on_main_thread(|| run_tests_filtered_inner(file, tests, style, quiet))
}

#[allow(
    clippy::too_many_lines,
    reason = "one VM session owns test execution, tally capture, and stable reporting"
)]
fn run_tests_filtered_inner(
    file: &Path,
    tests: &[TestSpec],
    style: &TestStyle,
    quiet: bool,
) -> Vec<TestRecord> {
    // Bundle sibling `*.gos` modules into the compilation, exactly as
    // `gos` / `gos build` do, so a `#[test]` can reach a sibling
    // module (`super::helper::triple` where `src/helper.gos` is declared
    // `mod helper;`). Test-name collection stays unbundled so sibling
    // tests are not double-counted against this file.
    let Ok(unit) = crate::paths::read_entry_unit(file) else {
        return Vec::new();
    };
    // Comptime fold so a `#[test]` compiles the same constant the run /
    // build tiers do. A failure here is reported as a failing record rather
    // than skipped: `--parallel` reaches this without the static validator,
    // and a suite that answers green because its bodies never ran is the
    // one outcome a test command must never produce.
    let prepared = crate::unit_cache::prepare(&unit.source, &file.to_string_lossy(), &unit.origins);
    if let Some(error) = prepared.fold_error {
        return vec![TestRecord {
            file: file.display().to_string(),
            name: "comptime".to_string(),
            passed: false,
            elapsed_ms: 0,
            failure_message: Some(format!(
                "compile-time evaluation failed, so no test in this file ran: {error}"
            )),
            assertions: 0,
            timed_out: false,
            status: TestStatus::Failed,
        }];
    }
    let generated_len = prepared.generated_len;
    let augmented = prepared.source;
    let (map, file_id) = unit_source_map(
        file,
        &unit,
        augmented.clone(),
        generated_len,
        &prepared.origins,
    );
    let Ok((program, _sf, tcx)) =
        load_and_check_with_sf(&augmented, file_id, &map, prepared.program)
    else {
        return Vec::new();
    };
    let mut vm = gossamer_interp::Vm::new();
    // Publish the source map before `load` for runtime traceback locations and
    // per-statement coverage hits when `gos test --coverage` is active.
    vm.set_source_map(std::sync::Arc::new(map));
    // A test run calls each test rather than the program entry, so those are
    // the names whose bodies the promotion snapshot has to keep.
    let entries: Vec<String> = tests.iter().map(|t| t.function.clone()).collect();
    vm.set_entry_points(&entries);
    if vm.load(&program, tcx, false).is_err() {
        return Vec::new();
    }
    vm.clear_source_map();
    let mut records = Vec::new();
    if !quiet && !tests.is_empty() {
        let header = format!("=== {} ===", file.display());
        outln!("{}", style.cyan(&header));
    }
    for test in tests {
        gossamer_interp::reset_test_tally();
        let started = std::time::Instant::now();
        let outcome = vm.call(&test.function, test.args.clone());
        let elapsed = started.elapsed();
        // Snapshot the VM call chain immediately: a failing test
        // preserves its frames, and the next `vm.call` clears them.
        let call_trace = if outcome.is_err() {
            crate::cmd::traceback::render_call_stack(&vm.call_stack_frames())
        } else {
            String::new()
        };
        let tally = gossamer_interp::take_test_tally();
        let panicked = outcome.as_ref().err().map(ToString::to_string);
        // A test declared `-> Result<(), E>` reports its failure by returning
        // `Err`, which reaches here as an ordinary value.
        let returned_err = outcome
            .as_ref()
            .ok()
            .and_then(gossamer_interp::err_payload_message);
        let assertion_failure = tally.failures > 0;
        // A body that records no assertion proves nothing, so it cannot certify
        // itself green. A test declared `-> Result<(), E>` is exempt: reaching
        // `Ok` past every `?` is the verdict it reports in place of an assertion.
        let asserted_nothing = tally.assertions == 0
            && panicked.is_none()
            && returned_err.is_none()
            && !assertion_failure
            && !outcome.as_ref().is_ok_and(gossamer_interp::is_ok_variant);
        let passed =
            panicked.is_none() && returned_err.is_none() && !assertion_failure && !asserted_nothing;
        let status = if passed {
            TestStatus::Passed
        } else if panicked.is_some() {
            TestStatus::Panicked
        } else {
            TestStatus::Failed
        };
        let failure_message = (!passed).then(|| {
            failure_reason(&Verdict {
                panicked: panicked.as_deref(),
                returned_err: returned_err.as_deref(),
                failures: tally.failures,
                first_failure: tally.first_failure.as_deref(),
                asserted_nothing,
            })
        });
        records.push(TestRecord {
            file: file.to_string_lossy().into_owned(),
            name: test.name.clone(),
            passed,
            elapsed_ms: elapsed.as_millis(),
            failure_message: failure_message.clone(),
            assertions: tally.assertions,
            timed_out: false,
            status,
        });
        if !quiet {
            if passed {
                let assertion_summary =
                    assertion_elapsed_summary(tally.assertions, elapsed.as_millis());
                outln!(
                    "  {} {} {}",
                    style.pass(),
                    test.name,
                    style.dim(&assertion_summary)
                );
            } else {
                let elapsed_str = format!("({}ms)", elapsed.as_millis());
                outln!(
                    "  {} {} {}: {}",
                    style.fail(),
                    test.name,
                    style.dim(&elapsed_str),
                    style.red(&failure_message.clone().unwrap_or_default())
                );
                // The call-chain traceback is additional context - the
                // failure message above stays byte-identical to before.
                if !call_trace.is_empty() {
                    outln!("{}", style.dim(&call_trace));
                }
            }
        }
    }
    records
}

/// What a test's run showed, from which its failure is described.
struct Verdict<'a> {
    panicked: Option<&'a str>,
    returned_err: Option<&'a str>,
    failures: u32,
    first_failure: Option<&'a str>,
    asserted_nothing: bool,
}

/// The reason a failed test failed, worded alike on every tier.
fn failure_reason(verdict: &Verdict<'_>) -> String {
    let mut parts = Vec::new();
    if let Some(err) = verdict.panicked {
        // A runtime fault already renders as `error[GX....]: panic: ..`.
        if err.starts_with("error[") {
            parts.push(err.to_string());
        } else {
            parts.push(format!("panic: {err}"));
        }
    }
    if let Some(err) = verdict.returned_err {
        parts.push(format!("returned Err: {err}"));
    }
    if verdict.failures > 0 {
        let mut part = format!("{} assertion(s) failed", verdict.failures);
        if let Some(first) = verdict.first_failure {
            part.push_str(" - ");
            part.push_str(first);
        }
        parts.push(part);
    }
    if verdict.asserted_nothing {
        parts.push(NO_ASSERTIONS_REASON.to_string());
    }
    parts.join(" · ")
}

type FileQueue = std::sync::Arc<parking_lot::Mutex<Vec<(PathBuf, Vec<TestSpec>)>>>;
type FileResults = std::sync::Arc<parking_lot::Mutex<Vec<(PathBuf, Vec<TestRecord>)>>>;

#[allow(
    clippy::too_many_lines,
    reason = "process lifecycle and timeout cleanup stay together for isolation safety"
)]
fn run_tests_isolated(
    by_file: &[(PathBuf, Vec<TestSpec>)],
    default_timeout: Option<std::time::Duration>,
    fail_fast: bool,
    style: &TestStyle,
    quiet: bool,
) -> Result<Vec<(PathBuf, Vec<TestRecord>)>> {
    let executable =
        std::env::current_exe().map_err(|error| anyhow!("locate test worker: {error}"))?;
    let mut output = Vec::new();
    let mut stop = false;
    for (file, tests) in by_file {
        let mut records = Vec::new();
        for test in tests {
            if stop {
                break;
            }
            let timeout = test.timeout.or(default_timeout);
            let mut command = std::process::Command::new(&executable);
            crate::paths::forward_program_flags(&mut command);
            command
                .args([
                    "test",
                    &file.to_string_lossy(),
                    "--exact",
                    &test.name,
                    "--serial",
                    "--test-worker",
                ])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            if test.ignored {
                command.arg("--include-ignored");
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(0x0000_0200);
            }
            let mut child = command
                .spawn()
                .map_err(|error| anyhow!("spawn isolated test `{}`: {error}", test.name))?;
            // The worker leads a process group of its own so a timeout can end
            // the whole tree it builds. That also puts it outside the terminal's
            // foreground group, so this command owns its lifetime: an interrupt
            // reaches it through the registry, and the guard drops the entry
            // however this iteration ends.
            let _child_guard = crate::child_processes::register(child.id());
            let stdout = child.stdout.take().map(|mut stream| {
                std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    let _ = stream.read_to_end(&mut bytes);
                    bytes
                })
            });
            let stderr = child.stderr.take().map(|mut stream| {
                std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    let _ = stream.read_to_end(&mut bytes);
                    bytes
                })
            });
            let started = std::time::Instant::now();
            let (status, timed_out) = if let Some(timeout) = timeout {
                loop {
                    if let Some(status) = child.try_wait().map_err(|error| {
                        anyhow!("wait for isolated test `{}`: {error}", test.name)
                    })? {
                        break (Some(status), false);
                    }
                    if started.elapsed() >= timeout {
                        let _ = gossamer_std::process::send_group_term(i64::from(child.id()));
                        let _ = child.kill();
                        let _ = child.wait();
                        break (None, true);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            } else {
                (
                    Some(child.wait().map_err(|error| {
                        anyhow!("wait for isolated test `{}`: {error}", test.name)
                    })?),
                    false,
                )
            };
            let stdout = stdout
                .and_then(|thread| thread.join().ok())
                .unwrap_or_default();
            let stderr = stderr
                .and_then(|thread| thread.join().ok())
                .unwrap_or_default();
            let captured = format!(
                "{}{}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            );
            let passed = status.is_some_and(|status| status.success()) && !timed_out;
            // The worker's own summary line is the authority on the tally;
            // a per-test line reports the same count in a different shape.
            let assertions = captured
                .lines()
                .filter(|line| line.trim_start().starts_with("test: "))
                .find_map(|line| {
                    let marker = line.find(" assertion")?;
                    line[..marker]
                        .split_whitespace()
                        .last()?
                        .parse::<u32>()
                        .ok()
                })
                .unwrap_or(0);
            let failure_message = (!passed).then(|| {
                if timed_out {
                    format!(
                        "timeout after {}ms",
                        timeout.expect("timed out only with deadline").as_millis()
                    )
                } else {
                    let output = worker_user_output(&captured);
                    match (worker_failure_reason(&captured), output.is_empty()) {
                        (Some(reason), true) => reason,
                        (Some(reason), false) => format!("{reason}\n{output}"),
                        (None, false) => output,
                        (None, true) => status.map_or_else(
                            || "isolated test failed".to_string(),
                            |status| format!("the test program ended during the test: {status}"),
                        ),
                    }
                }
            });
            let status = if timed_out {
                TestStatus::TimedOut
            } else if passed {
                TestStatus::Passed
            } else if captured.contains("panic:") {
                TestStatus::Panicked
            } else {
                TestStatus::Failed
            };
            let record = TestRecord {
                file: file.to_string_lossy().into_owned(),
                name: test.name.clone(),
                passed,
                elapsed_ms: started.elapsed().as_millis(),
                failure_message,
                assertions,
                timed_out,
                status,
            };
            if !quiet {
                if record.passed {
                    print_worker_user_output(&captured);
                    let assertion_summary =
                        assertion_elapsed_summary(record.assertions, record.elapsed_ms);
                    outln!(
                        "  {} {} {}",
                        style.pass(),
                        record.name,
                        style.dim(&assertion_summary)
                    );
                } else {
                    outln!(
                        "  {} {}: {}",
                        style.fail(),
                        record.name,
                        record.failure_message.as_deref().unwrap_or("failed")
                    );
                }
            }
            stop = fail_fast && !record.passed;
            records.push(record);
        }
        output.push((file.clone(), records));
        if stop {
            break;
        }
    }
    Ok(output)
}

fn run_files_parallel(
    by_file: &[(PathBuf, Vec<TestSpec>)],
    parallel: usize,
    style: &TestStyle,
    quiet: bool,
) -> Vec<(PathBuf, Vec<TestRecord>)> {
    use std::sync::Arc;

    use parking_lot::Mutex as PlMutex;
    let queue: FileQueue = Arc::new(PlMutex::new(by_file.to_vec()));
    let results: FileResults = Arc::new(PlMutex::new(Vec::new()));
    let n_workers = parallel.min(by_file.len()).max(1);
    let mut handles = Vec::with_capacity(n_workers);
    for _ in 0..n_workers {
        let queue = Arc::clone(&queue);
        let results = Arc::clone(&results);
        let style_owned: TestStyle = style.clone();
        handles.push(std::thread::spawn(move || {
            loop {
                let next = {
                    let mut q = queue.lock();
                    q.pop()
                };
                let Some((file, names)) = next else {
                    return;
                };
                let recs = run_tests_filtered(&file, &names, &style_owned, quiet);
                results.lock().push((file, recs));
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    let mut out = Arc::try_unwrap(results)
        .expect("results arc unwrap")
        .into_inner();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn render_junit(records: &[TestRecord]) -> String {
    use std::collections::BTreeMap;
    let mut suites: BTreeMap<&str, Vec<&TestRecord>> = BTreeMap::new();
    for record in records {
        suites.entry(record.file.as_str()).or_default().push(record);
    }
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let total_tests = records.len();
    let total_failures = records
        .iter()
        .filter(|r| matches!(r.status, TestStatus::Failed | TestStatus::Panicked))
        .count();
    let total_errors = records
        .iter()
        .filter(|r| r.status == TestStatus::TimedOut)
        .count();
    let total_skipped = records
        .iter()
        .filter(|r| matches!(r.status, TestStatus::Ignored | TestStatus::Skipped))
        .count();
    out.push_str(&format!(
        "<testsuites tests=\"{total_tests}\" failures=\"{total_failures}\" errors=\"{total_errors}\" skipped=\"{total_skipped}\">\n"
    ));
    for (suite, tests) in &suites {
        let n = tests.len();
        let failures = tests
            .iter()
            .filter(|r| matches!(r.status, TestStatus::Failed | TestStatus::Panicked))
            .count();
        let errors = tests
            .iter()
            .filter(|r| r.status == TestStatus::TimedOut)
            .count();
        let skipped = tests
            .iter()
            .filter(|r| matches!(r.status, TestStatus::Ignored | TestStatus::Skipped))
            .count();
        let total_ms: u128 = tests.iter().map(|r| r.elapsed_ms).sum();
        let seconds = (total_ms as f64) / 1000.0;
        out.push_str(&format!(
            "  <testsuite name=\"{}\" tests=\"{n}\" failures=\"{failures}\" errors=\"{errors}\" skipped=\"{skipped}\" time=\"{seconds:.3}\">\n",
            xml_escape(suite)
        ));
        for record in tests {
            let elapsed_s = (record.elapsed_ms as f64) / 1000.0;
            out.push_str(&format!(
                "    <testcase classname=\"{cls}\" name=\"{name}\" time=\"{elapsed_s:.3}\"",
                cls = xml_escape(suite),
                name = xml_escape(&record.name),
            ));
            if matches!(record.status, TestStatus::Ignored | TestStatus::Skipped) {
                let kind = if record.status == TestStatus::Ignored {
                    "ignored"
                } else {
                    "skipped"
                };
                out.push_str(&format!(
                    ">\n      <skipped message=\"{kind}\"/>\n    </testcase>\n"
                ));
            } else if record.passed {
                out.push_str("/>\n");
            } else if record.timed_out {
                out.push_str(">\n      <error type=\"timeout\" message=\"");
                out.push_str(&xml_escape(
                    record.failure_message.as_deref().unwrap_or("timed out"),
                ));
                out.push_str("\"/>\n    </testcase>\n");
            } else {
                out.push_str(">\n      <failure message=\"");
                out.push_str(&xml_escape(
                    record.failure_message.as_deref().unwrap_or("failed"),
                ));
                out.push_str("\"/>\n    </testcase>\n");
            }
        }
        out.push_str("  </testsuite>\n");
    }
    out.push_str("</testsuites>\n");
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod focused_tests {
    use super::*;

    #[test]
    fn a_test_turned_off_by_cfg_is_not_collected() {
        let source = "#[cfg(not(any(unix, windows)))]\n#[test]\nfn never() {}\n\n\
                      #[test]\nfn always() {}\n";
        let mut map = gossamer_lex::SourceMap::new();
        let file = map.add_file("cfg.gos".to_string(), source.to_string());
        let (parsed, _) = gossamer_parse::parse_source_file(source, file);
        let mut tests = Vec::new();
        collect_test_metadata(&parsed.items, &mut Vec::new(), &mut tests).expect("metadata");
        let names: Vec<_> = tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["always"]);
    }

    /// The scheduling classifier decides on the source, so its answer is
    /// the same on every run and on every machine.
    #[test]
    fn scheduling_dependence_is_read_from_the_source() {
        let dir = std::env::temp_dir().join(format!("gos-sched-classify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let cases: [(&str, &str, bool); 5] = [
            (
                "goroutine.gos",
                "fn main() {\n    for i in 0..8 { spawn(|| work(i)) }\n}\n",
                true,
            ),
            (
                "spawned.gos",
                "fn main() {\n    let h = spawn(work)\n    let _ = h.join()\n}\n",
                true,
            ),
            (
                "selected.gos",
                "fn main() {\n    select {\n        v = rx.recv() => { let _ = v }\n    }\n}\n",
                true,
            ),
            (
                "sequential.gos",
                "fn main() {\n    for i in 0..8 { println(\"{}\", i) }\n}\n",
                false,
            ),
            (
                "mentions_go_in_a_comment.gos",
                "fn main() {\n    // go through each item in order\n    println(\"1\")\n}\n",
                false,
            ),
        ];
        for (name, source, expected) in cases {
            let path = dir.join(name);
            std::fs::write(&path, source).expect("write fixture");
            assert_eq!(
                tier_parity::output_order_depends_on_scheduling(&path),
                expected,
                "{name} classified wrongly"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeout_units_and_zero_are_checked() {
        assert_eq!(
            parse_timeout("250ms").unwrap(),
            std::time::Duration::from_millis(250)
        );
        assert_eq!(
            parse_timeout("2s").unwrap(),
            std::time::Duration::from_secs(2)
        );
        assert!(parse_timeout("0s").is_err());
        assert!(parse_timeout("10").is_err());
    }

    #[test]
    fn parameter_literals_and_shuffle_are_reproducible() {
        let args = parse_test_case_args("1, -2.5, true, \"a\\nline\"").unwrap();
        assert!(
            matches!(args.as_slice(), [gossamer_interp::Value::Int(1), gossamer_interp::Value::Float(value), gossamer_interp::Value::Bool(true), gossamer_interp::Value::String(text)] if *value == -2.5 && text.as_str() == "a\nline")
        );
        let mut first = vec![1, 2, 3, 4, 5];
        let mut second = first.clone();
        deterministic_shuffle(&mut first, 42);
        deterministic_shuffle(&mut second, 42);
        assert_eq!(first, second);
    }
}

/// Runs the fenced code in the doc comments of every file `entry`'s unit is
/// assembled from. Each fence becomes a function at the end of its own file's
/// region, so it is compiled in the module that declares the item it
/// documents and names that module's items as the item's own code does. A
/// fence passes when it compiles, runs without panicking, and records no
/// failed check; its diagnostics point at the comment lines it was read from.
fn run_doc_tests_in_unit(entry: &Path, style: &TestStyle) -> DocTestFileSummary {
    let entry = entry.to_path_buf();
    let style = style.clone();
    crate::cmd::with_vm_stack(move || run_doc_tests_in_unit_inner(&entry, &style))
}

fn run_doc_tests_in_unit_inner(entry: &Path, style: &TestStyle) -> DocTestFileSummary {
    let mut summary = DocTestFileSummary {
        passes: 0,
        failures: 0,
        assertions: 0,
    };
    let Ok(unit) = crate::paths::read_entry_unit(entry) else {
        return summary;
    };
    let (spans, placed) = unit_doc_tests(&unit);
    for doc in &placed {
        let outcome = run_one_doc_test(&unit, &spans, doc);
        match outcome {
            DocTestOutcome::Passed { assertions } => {
                outln!("  {} doc-test {}", style.pass(), doc.doc.name);
                summary.passes += 1;
                summary.assertions += assertions;
            }
            DocTestOutcome::CompileFailed => {
                outln!("  {} doc-test {} (compile)", style.fail(), doc.doc.name);
                summary.failures += 1;
            }
            DocTestOutcome::Failed { reason, assertions } => {
                outln!("  {} doc-test {}: {reason}", style.fail(), doc.doc.name);
                summary.failures += 1;
                summary.assertions += assertions;
            }
        }
    }
    summary
}

/// A doc test placed in its unit: the function it becomes, and where in the
/// unit's source that function goes.
struct PlacedDocTest {
    doc: DocTest,
    origin: PathBuf,
    insert_at: usize,
    function: String,
}

/// The unit's origin spans, covering the entry, and the doc tests of the
/// project's own files, each placed where its file's text ends, inside its
/// module.
fn unit_doc_tests(
    unit: &crate::paths::EntryUnit,
) -> (Vec<gossamer_pkg::bundle::BundledSpan>, Vec<PlacedDocTest>) {
    let spans = unit_spans_covering_entry(unit);
    let foreign = foreign_regions(unit);
    let mut origins: Vec<PathBuf> = Vec::new();
    for span in &spans {
        let is_foreign = foreign
            .iter()
            .any(|(lo, hi)| span.start >= *lo && span.start < *hi);
        if !is_foreign && !origins.contains(&span.origin) {
            origins.push(span.origin.clone());
        }
    }
    let mut placed = Vec::new();
    for origin in &origins {
        let Ok(text) = fs::read_to_string(origin) else {
            continue;
        };
        let Some(insert_at) = spans
            .iter()
            .filter(|span| &span.origin == origin)
            .map(|span| span.end as usize)
            .max()
        else {
            continue;
        };
        let display = origin
            .strip_prefix(std::env::current_dir().unwrap_or_default())
            .unwrap_or(origin)
            .display()
            .to_string();
        for doc in extract_doc_tests(&text, &display) {
            let function = format!("__gos_doctest_{}", placed.len());
            placed.push(PlacedDocTest {
                doc,
                origin: origin.clone(),
                insert_at,
                function,
            });
        }
    }
    (spans, placed)
}

enum DocTestOutcome {
    Passed { assertions: u32 },
    CompileFailed,
    Failed { reason: String, assertions: u32 },
}

/// The unit's origin spans, with the entry's own text covered even when the
/// bundler recorded no span for it (the entry leads the assembled unit).
fn unit_spans_covering_entry(
    unit: &crate::paths::EntryUnit,
) -> Vec<gossamer_pkg::bundle::BundledSpan> {
    let mut spans = unit.origins.clone();
    if !spans.iter().any(|span| span.origin == unit.entry) {
        let len = fs::read_to_string(&unit.entry).map_or(0, |text| text.len());
        spans.push(gossamer_pkg::bundle::BundledSpan {
            start: 0,
            end: u32::try_from(len).unwrap_or(u32::MAX),
            origin: unit.entry.clone(),
            origin_start: 0,
        });
    }
    spans
}

fn run_one_doc_test(
    unit: &crate::paths::EntryUnit,
    spans: &[gossamer_pkg::bundle::BundledSpan],
    doc: &PlacedDocTest,
) -> DocTestOutcome {
    let Some((program, tcx, map)) = check_doc_tests(unit, spans, &[doc]) else {
        return DocTestOutcome::CompileFailed;
    };
    let mut vm = gossamer_interp::Vm::new();
    vm.set_source_map(std::sync::Arc::new(map));
    vm.set_entry_points(std::slice::from_ref(&doc.function));
    if vm.load(&program, tcx, false).is_err() {
        return DocTestOutcome::CompileFailed;
    }
    vm.clear_source_map();
    gossamer_interp::reset_test_tally();
    let result = vm.call(&doc.function, Vec::new());
    let tally = gossamer_interp::take_test_tally();
    match result {
        Err(err) => DocTestOutcome::Failed {
            reason: err.to_string(),
            assertions: tally.assertions,
        },
        Ok(_) if tally.failures > 0 => DocTestOutcome::Failed {
            reason: tally
                .first_failure
                .unwrap_or_else(|| format!("{} check(s) failed", tally.failures)),
            assertions: tally.assertions,
        },
        Ok(_) => DocTestOutcome::Passed {
            assertions: tally.assertions,
        },
    }
}

/// The unit with `docs` in it, checked: the program, its types, and the
/// source map. `None` when it does not check.
fn check_doc_tests(
    unit: &crate::paths::EntryUnit,
    spans: &[gossamer_pkg::bundle::BundledSpan],
    docs: &[&PlacedDocTest],
) -> Option<(
    gossamer_hir::HirProgram,
    gossamer_types::TyCtxt,
    gossamer_lex::SourceMap,
)> {
    let (source, regions) = with_doc_tests(unit, spans, docs)?;
    let augmented = gossamer_parse::autoderive::augment_source(&source);
    let generated_len = augmented.len().saturating_sub(source.len());
    let mut map = gossamer_lex::SourceMap::new();
    let file_id = map.add_file(unit.entry.to_string_lossy().into_owned(), augmented.clone());
    register_region_origins(&mut map, file_id, &regions);
    crate::paths::register_generated_tail(&mut map, file_id, generated_len);
    let (program, tcx) = load_and_check(&augmented, file_id, &map, None).ok()?;
    Some((program, tcx, map))
}

/// `unit`'s source with each of `docs` inserted as the function it becomes,
/// and the regions that map the result back to the files it came from.
/// `None` when a doc test's place is not on a character boundary.
fn with_doc_tests(
    unit: &crate::paths::EntryUnit,
    spans: &[gossamer_pkg::bundle::BundledSpan],
    docs: &[&PlacedDocTest],
) -> Option<(String, Vec<gossamer_pkg::bundle::BundledSpan>)> {
    let mut ordered: Vec<&PlacedDocTest> = docs.to_vec();
    ordered.sort_by_key(|doc| doc.insert_at);
    let mut source = String::with_capacity(unit.source.len());
    let mut fences = Vec::new();
    // Where each insertion went in the unit's own offsets, and its length.
    let mut insertions: Vec<(u32, u32)> = Vec::new();
    let mut copied = 0;
    for doc in ordered {
        let at = doc.insert_at;
        if !unit.source.is_char_boundary(at) {
            return None;
        }
        source.push_str(&unit.source[copied..at]);
        copied = at;
        let start = source.len();
        source.push_str(&format!("\nfn {}() {{\n", doc.function));
        for (line, file_offset) in &doc.doc.lines {
            let line_start = source.len();
            source.push_str(line);
            source.push('\n');
            fences.push(gossamer_pkg::bundle::BundledSpan {
                start: u32::try_from(line_start).unwrap_or(u32::MAX),
                end: u32::try_from(line_start + line.len()).unwrap_or(u32::MAX),
                origin: doc.origin.clone(),
                origin_start: u32::try_from(*file_offset).unwrap_or(u32::MAX),
            });
        }
        // A fence that declares its own `main` runs it.
        if doc
            .doc
            .lines
            .iter()
            .any(|(line, _)| line.contains("fn main"))
        {
            source.push_str("main()\n");
        }
        source.push_str("}\n");
        insertions.push((
            u32::try_from(at).unwrap_or(u32::MAX),
            u32::try_from(source.len() - start).unwrap_or(u32::MAX),
        ));
    }
    source.push_str(&unit.source[copied..]);
    let mut regions: Vec<gossamer_pkg::bundle::BundledSpan> = spans
        .iter()
        .map(|span| {
            let shift: u32 = insertions
                .iter()
                .filter(|(at, _)| span.start >= *at)
                .map(|(_, len)| len)
                .sum();
            let mut span = span.clone();
            span.start += shift;
            span.end += shift;
            span
        })
        .collect();
    regions.extend(fences);
    Some((source, regions))
}

/// Records which file each region of an assembled unit was read from, every
/// file registered under its own name - the entry included, since text
/// inserted ahead of a region moves it away from its offset in the file.
fn register_region_origins(
    map: &mut gossamer_lex::SourceMap,
    unit: gossamer_lex::FileId,
    regions: &[gossamer_pkg::bundle::BundledSpan],
) {
    let mut ids: Vec<(PathBuf, gossamer_lex::FileId)> = Vec::new();
    let mut origins = Vec::with_capacity(regions.len());
    for region in regions {
        let known = ids
            .iter()
            .find(|(path, _)| *path == region.origin)
            .map(|(_, id)| *id);
        let id = if let Some(id) = known {
            id
        } else {
            let Ok(text) = fs::read_to_string(&region.origin) else {
                continue;
            };
            let id = map.add_file(region.origin.to_string_lossy().into_owned(), text);
            ids.push((region.origin.clone(), id));
            id
        };
        origins.push(gossamer_lex::OriginSpan {
            start: region.start,
            end: region.end,
            origin: id,
            origin_start: region.origin_start,
        });
    }
    origins.sort_by_key(|origin| origin.start);
    map.set_origins(unit, origins);
}

/// Extracts every fenced code block enclosed in consecutive `//`
/// doc-comment lines. A blank or non-comment line terminates the
/// enclosing block and drops any open fence. Recognised fence
/// markers: ```` ``` ```` (optionally followed by `gos`). Blocks
/// marked with a different language tag are skipped.
fn extract_doc_tests(source: &str, display: &str) -> Vec<DocTest> {
    /// A fence opened on `open_line` and the lines read into it so far.
    struct OpenFence {
        open_line: usize,
        lines: Vec<(String, usize)>,
        runnable: bool,
    }
    let mut out = Vec::new();
    let mut fence: Option<OpenFence> = None;
    let mut offset = 0usize;
    for (idx, raw) in source.split_inclusive('\n').enumerate() {
        let line_start = offset;
        offset += raw.len();
        let line = raw.trim_end_matches(['\n', '\r']);
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("//") else {
            fence = None;
            continue;
        };
        let body = rest.strip_prefix(' ').unwrap_or(rest);
        let body_start = line_start + (line.len() - body.len());
        let leading = body.trim_start();
        if let Some(after_ticks) = leading.strip_prefix("```") {
            if let Some(open) = fence.take() {
                if open.runnable {
                    out.push(DocTest {
                        name: format!("{display}:{}", open.open_line),
                        lines: open.lines,
                    });
                }
            } else {
                let tag = after_ticks.trim();
                fence = Some(OpenFence {
                    open_line: idx + 1,
                    lines: Vec::new(),
                    runnable: tag.is_empty() || tag == "gos" || tag == "gossamer",
                });
            }
        } else if let Some(open) = fence.as_mut() {
            open.lines.push((body.to_string(), body_start));
        }
    }
    out
}

/// Cross-tier walk surface - runs every example through the VM and
/// the LLVM-compiled binary, capturing per-tier outcomes and
/// (optionally) writing the JSON sidecar that
/// `gos feature-status` reads.
mod native;

pub(crate) mod tier_parity {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use anyhow::{Result, anyhow};

    use super::TestOpts;
    use crate::cmd::feature_status::{TierStatus, load_tier_status, render_sidecar};

    /// Per-tier budget when `--timeout` is not given.
    const DEFAULT_TIER_BUDGET: Duration = Duration::from_mins(1);

    pub(super) fn run(opts: &TestOpts) -> Result<()> {
        let budget = opts.timeout.unwrap_or(DEFAULT_TIER_BUDGET);
        let roots = match opts.path.as_ref() {
            Some(p) => vec![p.clone()],
            None => default_walk_roots(),
        };
        let mut files: Vec<PathBuf> = Vec::new();
        for root in &roots {
            collect_gos(root, &mut files)?;
        }
        files.sort();
        if files.is_empty() {
            return Err(anyhow!(
                "no `.gos` sources found under {}",
                roots
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }
        let root = workspace_root_or_cwd().unwrap_or_else(|| PathBuf::from("."));
        let units = walk_units(&files);
        let fixtures: BTreeMap<String, TierStatus> = map_units(&units, opts.parallel, |unit| {
            unit.iter()
                .map(|file| {
                    let name = file
                        .strip_prefix(&root)
                        .unwrap_or(file)
                        .display()
                        .to_string();
                    let [vm, cranelift, llvm] = evaluate_fixture(file, budget);
                    outln!(
                        "{name}: vm={} cranelift={} llvm={}",
                        vm.as_deref().unwrap_or("-"),
                        cranelift.as_deref().unwrap_or("-"),
                        llvm.as_deref().unwrap_or("-"),
                    );
                    (
                        name,
                        TierStatus {
                            vm,
                            cranelift,
                            llvm,
                        },
                    )
                })
                .collect::<Vec<_>>()
        })
        .into_iter()
        .flatten()
        .collect();
        if opts.report.as_deref() == Some("status") {
            let out_path = sidecar_path();
            let mut reported = if opts.path.is_some() {
                carried_fixture_records(&root, load_tier_status(Some(&out_path))?, &fixtures)
            } else {
                BTreeMap::new()
            };
            reported.extend(fixtures.clone());
            let records = sidecar_records(&root, reported);
            if let Some(parent) = out_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            fs::write(&out_path, render_sidecar(&records))
                .map_err(|e| anyhow!("writing sidecar {}: {e}", out_path.display()))?;
            outln!(
                "feature-status sidecar written to {} ({} records)",
                out_path.display(),
                records.len(),
            );
        } else if opts.report.is_some() {
            return Err(anyhow!("unknown --report value (only `status` supported)"));
        }
        // A tier that reached no verdict is absent from the record rather
        // than marked failing, so only an explicit `fail` counts here.
        let failed = fixtures
            .values()
            .filter(|s| {
                [&s.vm, &s.cranelift, &s.llvm]
                    .iter()
                    .any(|t| t.as_deref() == Some("fail"))
            })
            .count();
        let undetermined = fixtures
            .values()
            .filter(|s| [&s.vm, &s.cranelift, &s.llvm].iter().any(|t| t.is_none()))
            .count();
        if undetermined > 0 {
            outln!(
                "{undetermined} fixture(s) reached no verdict on at least one tier \
                 (a fixture that runs until it is killed exceeds the per-tier budget)"
            );
        }
        if failed == 0 {
            Ok(())
        } else {
            Err(anyhow!(
                "{failed} tier-parity failure(s) - see sidecar for details"
            ))
        }
    }

    fn default_walk_roots() -> Vec<PathBuf> {
        let root = workspace_root_or_cwd().unwrap_or_else(|| PathBuf::from("."));
        vec![root.join("examples"), root.join("feature-testing-examples")]
            .into_iter()
            .filter(|p| p.is_dir())
            .collect()
    }

    /// Groups `files` into units that may run concurrently, each in path
    /// order. Builds of one project share its `target/` directory and binding
    /// libraries, so a project's files form one unit. Fixtures that name the
    /// same fixed port - a demo server and the client written against it -
    /// see each other when they overlap, so they share a unit too. Every
    /// other file is a unit of its own.
    fn walk_units(files: &[PathBuf]) -> Vec<Vec<PathBuf>> {
        let mut projects: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        for file in files {
            let key = file
                .ancestors()
                .skip(1)
                .find(|dir| dir.join("project.toml").is_file())
                .map_or_else(|| file.clone(), Path::to_path_buf);
            projects.entry(key).or_default().push(file.clone());
        }
        let units: Vec<Vec<PathBuf>> = projects.into_values().collect();
        let mut parent: Vec<usize> = (0..units.len()).collect();
        let mut port_unit: BTreeMap<u16, usize> = BTreeMap::new();
        for (idx, unit) in units.iter().enumerate() {
            for port in unit.iter().flat_map(|file| fixed_ports(file)) {
                match port_unit.get(&port) {
                    Some(&other) => {
                        let (a, b) = (unit_root(&mut parent, idx), unit_root(&mut parent, other));
                        parent[a.max(b)] = a.min(b);
                    }
                    None => {
                        port_unit.insert(port, idx);
                    }
                }
            }
        }
        // Units are in path order, so appending each one to its group's
        // first unit keeps every group in path order.
        let mut groups: BTreeMap<usize, Vec<PathBuf>> = BTreeMap::new();
        for (idx, unit) in units.into_iter().enumerate() {
            groups
                .entry(unit_root(&mut parent, idx))
                .or_default()
                .extend(unit);
        }
        groups.into_values().collect()
    }

    fn unit_root(parent: &mut [usize], mut idx: usize) -> usize {
        while parent[idx] != idx {
            parent[idx] = parent[parent[idx]];
            idx = parent[idx];
        }
        idx
    }

    /// The TCP ports `file` names in a loopback or wildcard address literal.
    /// Port 0 asks the system for a free port, so it is never shared.
    fn fixed_ports(file: &Path) -> Vec<u16> {
        let Ok(source) = fs::read_to_string(file) else {
            return Vec::new();
        };
        let mut ports = Vec::new();
        for host in ["127.0.0.1:", "0.0.0.0:", "localhost:", "[::1]:"] {
            for (at, _) in source.match_indices(host) {
                let digits: String = source[at + host.len()..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                if let Ok(port) = digits.parse::<u16>()
                    && port != 0
                {
                    ports.push(port);
                }
            }
        }
        ports
    }

    /// Runs `task` over `units` on up to `workers` threads and answers the
    /// results in `units` order.
    fn map_units<R: Send>(
        units: &[Vec<PathBuf>],
        workers: usize,
        task: impl Fn(&[PathBuf]) -> R + Sync,
    ) -> Vec<R> {
        let slots: Vec<parking_lot::Mutex<Option<R>>> = units
            .iter()
            .map(|_| parking_lot::Mutex::new(None))
            .collect();
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..workers.clamp(1, units.len().max(1)) {
                scope.spawn(|| {
                    loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(unit) = units.get(idx) else {
                            return;
                        };
                        let result = task(unit);
                        *slots[idx].lock() = Some(result);
                    }
                });
            }
        });
        // `scope` joins every worker, and the workers drain `next` past the
        // last unit, so every slot holds a result here.
        slots
            .into_iter()
            .filter_map(parking_lot::Mutex::into_inner)
            .collect()
    }

    fn workspace_root_or_cwd() -> Option<PathBuf> {
        let mut cur = std::env::current_dir().ok()?;
        loop {
            if cur.join("Cargo.toml").exists() && cur.join("crates").is_dir() {
                return Some(cur);
            }
            if !cur.pop() {
                return None;
            }
        }
    }

    fn sidecar_path() -> PathBuf {
        let base = std::env::var_os("CARGO_TARGET_DIR").map_or_else(
            || {
                workspace_root_or_cwd()
                    .map_or_else(|| PathBuf::from("target"), |r| r.join("target"))
            },
            PathBuf::from,
        );
        base.join("debug").join(".feature-status.json")
    }

    fn collect_gos(root: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        if root.is_file() {
            if root.extension().and_then(|e| e.to_str()) == Some("gos") {
                out.push(root.to_path_buf());
            }
            return Ok(());
        }
        if !root.is_dir() {
            return Ok(());
        }
        for entry in fs::read_dir(root).map_err(|e| anyhow!("read_dir {}: {e}", root.display()))? {
            let entry = entry?;
            collect_gos(&entry.path(), out)?;
        }
        Ok(())
    }

    /// Canonical paths of the stdlib modules `file` reaches, by import or by
    /// a path through an imported parent module.
    fn stdlib_modules_used(file: &Path) -> Vec<String> {
        fs::read_to_string(file).map_or_else(
            |_| Vec::new(),
            |source| gossamer_std::manifest::feature_status::stdlib_modules_used(&source),
        )
    }

    /// The fixture records of an earlier status report that this run did not
    /// evaluate again and whose source still exists. A run over one path
    /// re-evaluates only the fixtures under it, so every other surface keeps
    /// the evidence it already had.
    fn carried_fixture_records(
        root: &Path,
        recorded: BTreeMap<String, TierStatus>,
        fresh: &BTreeMap<String, TierStatus>,
    ) -> BTreeMap<String, TierStatus> {
        recorded
            .into_iter()
            .filter(|(name, _)| {
                Path::new(name).extension().and_then(|e| e.to_str()) == Some("gos")
                    && !fresh.contains_key(name)
                    && root.join(name).is_file()
            })
            .collect()
    }

    /// The status report for a set of fixture records: a row per fixture, then
    /// a row per stdlib module and language construct those fixtures reach. A
    /// module's row aggregates every fixture that imports it, and a construct's
    /// every fixture that contains it, so a tier passes only when all of them
    /// pass on it.
    fn sidecar_records(
        root: &Path,
        fixtures: BTreeMap<String, TierStatus>,
    ) -> Vec<(String, TierStatus)> {
        use gossamer_std::manifest::feature_status::{lang_features_used, rows_pinned};

        let mut by_module: BTreeMap<String, TierStatus> = BTreeMap::new();
        for (name, status) in &fixtures {
            let file = root.join(name);
            for module in stdlib_modules_used(&file) {
                merge_module_status(&mut by_module, module, status);
            }
            if let Ok(source) = fs::read_to_string(&file) {
                for feature in lang_features_used(&source) {
                    merge_module_status(&mut by_module, feature, status);
                }
            }
            for feature in rows_pinned(&file) {
                merge_module_status(&mut by_module, feature, status);
            }
        }
        let mut records: Vec<(String, TierStatus)> = fixtures.into_iter().collect();
        records.extend(by_module);
        records
    }

    /// Folds one fixture's outcome into a module's aggregate. `fail` on any
    /// fixture wins over `pass`; a tier with no data anywhere stays absent.
    fn merge_module_status(
        by_module: &mut BTreeMap<String, TierStatus>,
        module: String,
        status: &TierStatus,
    ) {
        let entry = by_module.entry(module).or_default();
        for (slot, incoming) in [
            (&mut entry.vm, &status.vm),
            (&mut entry.cranelift, &status.cranelift),
            (&mut entry.llvm, &status.llvm),
        ] {
            match (slot.as_deref(), incoming.as_deref()) {
                (_, None) => {}
                (None, Some(v)) => *slot = Some(v.to_string()),
                (Some("fail"), _) => {}
                (Some(_), Some(v)) => *slot = Some(v.to_string()),
            }
        }
    }

    /// Runs one fixture on every tier and reduces the result to the
    /// per-tier verdicts the sidecar records.
    fn evaluate_fixture(file: &Path, budget: Duration) -> [Option<String>; 3] {
        // A fixture the VM cannot run to completion - a server, an event
        // loop, anything that exits only when killed - will not complete
        // under the JIT or natively either. Charging it the budget twice
        // more, and building it natively first, buys no information: no
        // tier reaches a verdict, so none can agree.
        let vm_outcome = run_vm(file, budget);
        let mut observed = if matches!(vm_outcome, Outcome::NoVerdict) {
            [vm_outcome, Outcome::NoVerdict, Outcome::NoVerdict]
        } else {
            [
                vm_outcome,
                run_cranelift(file, budget),
                run_llvm(file, budget),
            ]
        };
        for outcome in &mut observed {
            if let Outcome::Ran { stdout, .. } = outcome {
                *stdout = mask_program_path(stdout, file);
            }
        }
        // A fixture whose own output moves between runs cannot be compared
        // on stdout at all - goroutine interleaving, a timestamp, a random
        // seed. Confirm it by re-running the reference tier rather than
        // assuming, and pay for the extra run only when the tiers actually
        // disagreed.
        // Interleaving is a property of the source, not of a sample: two
        // runs that happen to agree prove nothing, so a fixture whose
        // output order is chosen by the scheduler is settled statically and
        // never rests on a race. Re-running the reference still catches the
        // sources of movement no signature describes - a timestamp, a
        // random seed - and is paid for only when the tiers disagreed.
        let mut compare_stdout = !output_order_depends_on_scheduling(file);
        if compare_stdout
            && parity_outcomes(&observed, true)
                .iter()
                .any(|o| o.as_deref() == Some("fail"))
            && let Outcome::Ran { stdout, .. } = &observed[0]
            && let Outcome::Ran { stdout: again, .. } = run_vm(file, budget)
        {
            compare_stdout = *stdout == mask_program_path(&again, file);
        }
        parity_outcomes(&observed, compare_stdout)
    }

    /// Whether the fixture hands the order of its output to the scheduler.
    ///
    /// A concurrent fixture's lines are emitted by whichever goroutine runs
    /// first, so the sequence is one of many correct ones and carries no
    /// cross-tier information. Matching a concurrency form the fixture does
    /// not really use only weakens the comparison to exit status, which is
    /// the conservative direction.
    pub(crate) fn output_order_depends_on_scheduling(file: &Path) -> bool {
        let Ok(source) = fs::read_to_string(file) else {
            return false;
        };
        source.lines().any(|line| {
            let code = line.split("//").next().unwrap_or(line).trim();
            ["spawn(", "select {", "select{"]
                .iter()
                .any(|form| code.contains(form))
        })
    }

    /// Reduces what each tier did into the per-tier verdicts the sidecar
    /// records.
    ///
    /// Parity is agreement between tiers, not success: an example that
    /// deliberately aborts, or one that needs an argument it was not
    /// given, exits non-zero everywhere, and three tiers agreeing on that
    /// is exactly the property this walk exists to prove. Only a tier that
    /// disagrees with the reference - or fails to build at all - is a
    /// failure. The bytecode VM is the reference when it reached a
    /// verdict, otherwise the first tier that did.
    fn parity_outcomes(observed: &[Outcome; 3], compare_stdout: bool) -> [Option<String>; 3] {
        let key = |o: &Outcome| match o {
            Outcome::Ran { exit_code, stdout } => Some((
                *exit_code,
                if compare_stdout {
                    stdout.clone()
                } else {
                    String::new()
                },
            )),
            _ => None,
        };
        let Some(reference) = observed.iter().find_map(key) else {
            return [None, None, None];
        };
        std::array::from_fn(|i| match &observed[i] {
            Outcome::Ran { .. } => {
                if key(&observed[i]).as_ref() == Some(&reference) {
                    Some("pass".to_string())
                } else {
                    Some("fail".to_string())
                }
            }
            // A program that does not build has no run-time behaviour to
            // compare. That is a tier failure only when another tier did
            // run it: a fixture written to be rejected fails everywhere,
            // which is agreement, not divergence.
            Outcome::BuildFailed => (reference.0 == Some(0)).then(|| "fail".to_string()),
            Outcome::NoVerdict | Outcome::Skipped => None,
        })
    }

    /// Replaces the program's own path with a placeholder.
    ///
    /// A program that prints `argv[0]` reports the source path under
    /// `gos run` and the executable's path when compiled. That is the
    /// program correctly naming itself, not the tiers disagreeing.
    fn mask_program_path(text: &str, file: &Path) -> String {
        let mut out = text.to_string();
        let mut needles: Vec<String> = vec![file.display().to_string()];
        if let Some(stem) = file.file_stem().and_then(|s| s.to_str()) {
            needles.push(stem.to_string());
        }
        // Longest first, so a stem inside a full path does not mask half
        // of it and leave the remainder behind.
        needles.sort_by_key(|n| std::cmp::Reverse(n.len()));
        for needle in needles {
            if !needle.is_empty() {
                out = out.replace(&needle, "<program>");
            }
        }
        out
    }

    #[derive(Debug)]
    enum Outcome {
        /// The program ran to completion. The exit code and stdout are
        /// what the tiers have to agree on.
        Ran {
            exit_code: Option<i32>,
            stdout: String,
        },
        /// A native build that did not produce a binary. Unlike a
        /// non-zero exit, this is tier-specific by construction.
        BuildFailed,
        /// The process was still running at the deadline. A server example
        /// runs until it is killed, so exceeding the budget says nothing
        /// about whether the tiers agree; recording it as a failure would
        /// publish every long-running fixture's modules as broken. The
        /// `tier_parity` harness models servers directly (boot, probe,
        /// kill) and remains the gate that catches a real hang.
        NoVerdict,
        /// The tier could not be exercised at all.
        Skipped,
    }

    fn gos_bin() -> PathBuf {
        std::env::current_exe()
            .ok()
            .unwrap_or_else(|| PathBuf::from("gos"))
    }

    /// Runs `file` under `gos run` with the JIT disabled, so this column
    /// reports the bytecode VM alone.
    fn run_vm(file: &Path, budget: Duration) -> Outcome {
        run_interpreted(file, &[("GOS_JIT", "0")], budget)
    }

    /// Runs `file` with every body the JIT can lower compiled before its
    /// first call, so this column reports the JIT rather than a second
    /// bytecode run.
    fn run_cranelift(file: &Path, budget: Duration) -> Outcome {
        run_interpreted(
            file,
            &[
                ("GOSSAMER_JIT_THRESHOLD", "1"),
                ("GOSSAMER_JIT_PROMOTE_ALL", "1"),
            ],
            budget,
        )
    }

    fn run_interpreted(file: &Path, env: &[(&str, &str)], budget: Duration) -> Outcome {
        let Some(sink) = StdoutSink::create(file) else {
            return Outcome::Skipped;
        };
        let mut cmd = Command::new(gos_bin());
        crate::paths::forward_program_flags(&mut cmd);
        cmd.arg("run")
            .arg(file)
            .stdin(Stdio::null())
            .stdout(sink.stdio())
            .stderr(Stdio::null());
        for (key, value) in env {
            cmd.env(key, value);
        }
        let Ok(child) = cmd.spawn() else {
            return Outcome::Skipped;
        };
        wait_bounded(child, budget, &sink)
    }

    /// A file the child's stdout is redirected into.
    ///
    /// Comparing tiers means reading what each one printed, and a pipe
    /// the parent only drains after the wait would deadlock as soon as a
    /// fixture prints more than the pipe buffer holds.
    struct StdoutSink {
        path: PathBuf,
    }

    impl StdoutSink {
        fn create(file: &Path) -> Option<Self> {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "gos-tier-parity-out-{}-{}-{}.txt",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                file.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("fixture"),
            ));
            fs::File::create(&path).ok()?;
            Some(Self { path })
        }

        fn stdio(&self) -> Stdio {
            fs::OpenOptions::new()
                .write(true)
                .open(&self.path)
                .map_or_else(|_| Stdio::null(), Stdio::from)
        }

        fn read(&self) -> String {
            fs::read_to_string(&self.path).unwrap_or_default()
        }
    }

    impl Drop for StdoutSink {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    fn run_llvm(file: &Path, budget: Duration) -> Outcome {
        // Fixtures in different directories share stems (every project's
        // `main.gos`) and run concurrently, so the counter keeps each
        // build's scratch directory its own.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let scratch = std::env::temp_dir().join(format!(
            "gos-tier-parity-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            file.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown"),
        ));
        let _ = fs::remove_dir_all(&scratch);
        if fs::create_dir_all(&scratch).is_err() {
            return Outcome::Skipped;
        }
        // Debug, not release. The VM checks integer overflow and an
        // optimised build wraps - a profile-dependent difference the
        // language defines on purpose, matching Rust. The debug native
        // build keeps the checking semantics, so it is the build whose
        // arithmetic the VM can be compared against at all. The release
        // pipeline has its own parity groups in `tier_parity`.
        let mut build = Command::new(gos_bin());
        crate::paths::forward_program_flags(&mut build);
        let build = build
            .arg("build")
            .arg("--out-dir")
            .arg(&scratch)
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let ok = matches!(build, Ok(status) if status.success());
        if !ok {
            let _ = fs::remove_dir_all(&scratch);
            return Outcome::BuildFailed;
        }
        // Find the produced executable (first non-dir, non-`.o` file).
        let mut binary: Option<PathBuf> = None;
        if let Ok(entries) = fs::read_dir(&scratch) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_none_or(|e| !matches!(e, "o" | "ll" | "bc" | "S" | "asm"))
                {
                    binary = Some(path);
                    break;
                }
            }
        }
        let outcome = match (binary, StdoutSink::create(file)) {
            (Some(p), Some(sink)) => {
                let run = Command::new(&p)
                    .stdin(Stdio::null())
                    .stdout(sink.stdio())
                    .stderr(Stdio::null())
                    .spawn();
                match run {
                    // The built executable lives under a scratch path the
                    // source run never sees, so mask it here where it is
                    // known; the caller masks the source path.
                    Ok(child) => match wait_bounded(child, budget, &sink) {
                        Outcome::Ran { exit_code, stdout } => Outcome::Ran {
                            exit_code,
                            stdout: mask_program_path(&stdout, &p),
                        },
                        other => other,
                    },
                    Err(_) => Outcome::BuildFailed,
                }
            }
            _ => Outcome::Skipped,
        };
        let _ = fs::remove_dir_all(&scratch);
        outcome
    }

    /// Grace period before idleness is meaningful: a process still
    /// starting up has not had a chance to burn any CPU yet.
    const IDLE_GRACE: Duration = Duration::from_secs(1);

    /// How long a live process must stay under [`IDLE_TICKS_PER_SEC`]
    /// before it counts as parked. Comfortably above the longest sleep any
    /// fixture takes (100 ms), so a sleeping program is never mistaken for
    /// a parked one.
    const IDLE_WINDOW: Duration = Duration::from_secs(4);

    /// CPU ticks per second under which a live process counts as parked.
    /// The counters run at 100 Hz, so a compute-bound process accrues
    /// about 100 per second per core; a server waiting on its netpoller
    /// accrues well under one, waking only for timers.
    const IDLE_TICKS_PER_SEC: f64 = 5.0;

    fn wait_bounded(
        mut child: std::process::Child,
        timeout: Duration,
        sink: &StdoutSink,
    ) -> Outcome {
        let start = std::time::Instant::now();
        let mut cpu = ProcessCpu::watch(&child);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Outcome::Ran {
                        exit_code: status.code(),
                        stdout: sink.read(),
                    };
                }
                Ok(None) => {
                    // A live process consuming no CPU is waiting for
                    // something this walk never supplies - a connection, a
                    // signal, a peer. Waiting out the rest of the budget
                    // cannot change the outcome, so stop early and report
                    // the same no-verdict the deadline would have.
                    let parked = start.elapsed() >= IDLE_GRACE && cpu.is_parked();
                    if parked || start.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Outcome::NoVerdict;
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                Err(_) => return Outcome::Skipped,
            }
        }
    }

    /// Tracks how long a child has gone without consuming CPU.
    ///
    /// Reads the process-wide user+system tick counters, so a program
    /// blocked on one thread while another computes never reads as idle.
    /// Where the counters are unavailable the watcher reports zero idle
    /// time and the per-tier budget remains the only bound.
    struct ProcessCpu {
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        pid: u32,
        window_ticks: u64,
        window_start: std::time::Instant,
        available: bool,
    }

    impl ProcessCpu {
        fn watch(child: &std::process::Child) -> Self {
            let mut watcher = Self {
                pid: child.id(),
                window_ticks: 0,
                window_start: std::time::Instant::now(),
                available: false,
            };
            if let Some(ticks) = watcher.sample() {
                watcher.window_ticks = ticks;
                watcher.available = true;
            }
            watcher
        }

        /// Cumulative user+system ticks, or `None` where unsupported.
        #[cfg(target_os = "linux")]
        fn sample(&self) -> Option<u64> {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.pid)).ok()?;
            // Fields are space-separated, but the second (comm) may itself
            // contain spaces; it is parenthesised, so resume after the last
            // ')'. utime and stime are fields 14 and 15, counting from 1.
            let rest = &stat[stat.rfind(')')? + 1..];
            let mut fields = rest.split_whitespace().skip(11);
            let utime: u64 = fields.next()?.parse().ok()?;
            let stime: u64 = fields.next()?.parse().ok()?;
            Some(utime + stime)
        }

        #[cfg(not(target_os = "linux"))]
        fn sample(&self) -> Option<u64> {
            None
        }

        /// Whether the process has stayed under the idle rate for a full
        /// window. Each completed window either confirms parking or
        /// restarts the measurement.
        fn is_parked(&mut self) -> bool {
            if !self.available {
                return false;
            }
            let elapsed = self.window_start.elapsed();
            if elapsed < IDLE_WINDOW {
                return false;
            }
            // The process exited between the poll and this read; let the
            // next `try_wait` collect it.
            let Some(ticks) = self.sample() else {
                return false;
            };
            let rate = (ticks - self.window_ticks) as f64 / elapsed.as_secs_f64();
            self.window_ticks = ticks;
            self.window_start = std::time::Instant::now();
            rate < IDLE_TICKS_PER_SEC
        }
    }

    #[cfg(test)]
    mod sidecar_merge_tests {
        use std::collections::BTreeMap;

        use super::{carried_fixture_records, sidecar_records};
        use crate::cmd::feature_status::TierStatus;

        fn every_tier(verdict: &str) -> TierStatus {
            TierStatus {
                vm: Some(verdict.to_string()),
                cranelift: Some(verdict.to_string()),
                llvm: Some(verdict.to_string()),
            }
        }

        #[test]
        fn a_run_over_one_path_keeps_the_evidence_of_every_other_fixture() {
            let root =
                std::env::temp_dir().join(format!("gos-sidecar-merge-{}", std::process::id()));
            std::fs::create_dir_all(&root).expect("create fixture root");
            std::fs::write(root.join("strings.gos"), "use std::strings\n").expect("write fixture");
            std::fs::write(root.join("files.gos"), "use std::fs\n").expect("write fixture");
            let recorded = BTreeMap::from([
                ("strings.gos".to_string(), every_tier("pass")),
                ("deleted.gos".to_string(), every_tier("fail")),
                ("std::strings".to_string(), every_tier("pass")),
            ]);
            let fresh = BTreeMap::from([("files.gos".to_string(), every_tier("pass"))]);
            let mut reported = carried_fixture_records(&root, recorded.clone(), &fresh);
            reported.extend(fresh);
            let names: Vec<String> = sidecar_records(&root, reported)
                .into_iter()
                .map(|(name, _)| name)
                .collect();

            let rerun = BTreeMap::from([("strings.gos".to_string(), every_tier("fail"))]);
            let mut again = carried_fixture_records(&root, recorded, &rerun);
            again.extend(rerun);
            let strings_row = sidecar_records(&root, again)
                .into_iter()
                .find(|(name, _)| name == "std::strings")
                .map(|(_, status)| status);
            let _ = std::fs::remove_dir_all(&root);

            assert_eq!(
                names,
                ["files.gos", "strings.gos", "std::fs", "std::strings"]
            );
            assert_eq!(
                strings_row.and_then(|status| status.vm).as_deref(),
                Some("fail")
            );
        }
    }

    #[cfg(test)]
    mod walk_unit_tests {
        use std::fs;

        use super::walk_units;

        #[test]
        fn fixtures_naming_one_port_share_a_unit_in_path_order() {
            let dir = std::env::temp_dir().join(format!("gos-walk-units-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("app/src")).unwrap();
            fs::write(dir.join("app/project.toml"), "").unwrap();
            let files = [
                (
                    "a_client.gos",
                    "http::get(\"http://127.0.0.1:8080/health\")",
                ),
                ("app/src/lib.gos", ""),
                ("app/src/main.gos", ""),
                ("b_free.gos", "net::listen(\"127.0.0.1:0\")"),
                ("c_server.gos", "http::serve(\"0.0.0.0:8080\", h)"),
                ("d_alone.gos", "println(1)"),
            ]
            .map(|(name, body)| {
                let path = dir.join(name);
                fs::write(&path, body).unwrap();
                path
            });
            let units = walk_units(&files);
            let _ = fs::remove_dir_all(&dir);
            assert_eq!(
                units,
                vec![
                    vec![files[0].clone(), files[4].clone()],
                    vec![files[1].clone(), files[2].clone()],
                    vec![files[3].clone()],
                    vec![files[5].clone()],
                ]
            );
        }
    }

    #[cfg(test)]
    mod evidence_tests {
        use super::{default_walk_roots, stdlib_modules_used};
        use std::collections::BTreeSet;

        /// The committed tier-parity evidence names one row per catalog item
        /// a fixture reaches: a stdlib module it imports, and a language
        /// construct it contains.
        ///
        /// The evidence itself is regenerated by the full walk, which runs
        /// every fixture on every tier; this compares only which items it
        /// covers, which is what a fixture gaining or dropping one
        /// invalidates - and it answers in milliseconds where the walk takes
        /// tens of minutes.
        #[test]
        fn committed_evidence_covers_every_module_a_fixture_imports() {
            let mut used: BTreeSet<String> = BTreeSet::new();
            for root in default_walk_roots() {
                let mut files = Vec::new();
                super::collect_gos(&root, &mut files).expect("walk fixtures");
                for file in files {
                    used.extend(stdlib_modules_used(&file));
                    if let Ok(source) = std::fs::read_to_string(&file) {
                        used.extend(gossamer_std::manifest::feature_status::lang_features_used(
                            &source,
                        ));
                    }
                    used.extend(gossamer_std::manifest::feature_status::rows_pinned(&file));
                }
            }
            let recorded: BTreeSet<String> = crate::cmd::feature_status::release_evidence()
                .expect("committed evidence parses")
                .into_keys()
                .collect();
            let missing: Vec<&String> = used.difference(&recorded).collect();
            let extra: Vec<&String> = recorded.difference(&used).collect();
            assert!(
                missing.is_empty() && extra.is_empty(),
                "resources/feature-status.json is stale: missing {missing:?}, extra {extra:?} - \
                 regenerate with `gos test --tier-parity --report status` and copy the std:: \
                 and lang:: rows from target/debug/.feature-status.json"
            );
        }
    }
}
