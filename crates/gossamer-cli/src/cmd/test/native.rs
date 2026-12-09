//! `gos test --native`: each unit's tests run from one native executable.
//!
//! The unit is assembled as `gos build` assembles it, with `#[cfg(test)]`
//! items in. Its own `main`, if it has one, is renamed, and a generated
//! module runs the tests the arguments name, one at a time, each in a
//! goroutine of its own so a panic fails that test alone. Around each test
//! it writes a start and an end line, the end carrying the tally the runtime
//! counted. The runner reads them from one pipe shared by the program's
//! stdout and stderr, so the output between them is that test's. A test that
//! ends the process, or overruns its timeout, fails, and the tests after it
//! run in a new process.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use gossamer_ast::visitor::{Visitor, walk_expr};

use super::{
    DocTestFileSummary, TestRecord, TestReturn, TestSpec, TestStatus, TestStyle, Verdict,
    assertion_elapsed_summary, failure_reason,
};
use crate::paths::EntryUnit;

/// What every line the test program writes for the runner begins with.
const MARK: &str = "\u{1}gostest\t";

/// The name the unit's own `main` takes in the test program.
const PROGRAM_MAIN: &str = "__gos_program_main";

/// One function the test program runs: a `#[test]` (or one of its cases),
/// or a doc test.
struct Case {
    name: String,
    /// The function's path from the unit root.
    path: Vec<String>,
    /// The `#[test_case(..)]` arguments as written.
    args: Option<String>,
    returns: TestReturn,
    timeout: Option<Duration>,
    doc: bool,
}

impl Case {
    fn of_test(test: &TestSpec) -> Self {
        let mut path = test.module.clone();
        path.push(test.function.clone());
        Self {
            name: test.name.clone(),
            path,
            args: test.case_source.clone(),
            returns: test.returns,
            timeout: test.timeout,
            doc: false,
        }
    }
}

/// What a native run found: each unit's test records, and the doc tests.
pub(super) struct NativeRun {
    pub(super) records: Vec<(PathBuf, Vec<TestRecord>)>,
    pub(super) docs: DocTestFileSummary,
}

/// Runs the tests of `by_file`, and the doc tests of every unit in `units`,
/// natively.
pub(super) fn run(
    units: &[PathBuf],
    by_file: &[(PathBuf, Vec<TestSpec>)],
    default_timeout: Option<Duration>,
    fail_fast: bool,
    style: &TestStyle,
    quiet: bool,
) -> NativeRun {
    let settings = Settings {
        default_timeout,
        fail_fast,
        style,
        quiet,
    };
    let mut outcome = NativeRun {
        records: Vec::new(),
        docs: DocTestFileSummary {
            passes: 0,
            failures: 0,
            assertions: 0,
        },
    };
    for file in units {
        let tests: &[TestSpec] = by_file
            .iter()
            .find(|(unit, _)| unit == file)
            .map_or(&[], |(_, tests)| tests.as_slice());
        let records = run_unit(file, tests, &settings, &mut outcome.docs);
        let failed = records.iter().any(|record| !record.passed);
        outcome.records.push((file.clone(), records));
        if fail_fast && (failed || outcome.docs.failures > 0) {
            break;
        }
    }
    outcome
}

/// How a unit's tests run and report.
struct Settings<'a> {
    default_timeout: Option<Duration>,
    fail_fast: bool,
    style: &'a TestStyle,
    quiet: bool,
}

fn run_unit(
    file: &Path,
    tests: &[TestSpec],
    settings: &Settings<'_>,
    docs: &mut DocTestFileSummary,
) -> Vec<TestRecord> {
    let built = match build(file, tests, settings, docs) {
        Ok(Some(built)) => built,
        Ok(None) => return Vec::new(),
        Err(error) => {
            let record = TestRecord {
                file: file.to_string_lossy().into_owned(),
                name: "build".to_string(),
                passed: false,
                elapsed_ms: 0,
                failure_message: Some(format!(
                    "the test program did not build, so no test in this file ran: {error}"
                )),
                assertions: 0,
                timed_out: false,
                status: TestStatus::Failed,
            };
            report(&record, false, "", settings);
            return vec![record];
        }
    };
    let (executable, cases) = built;
    let mut ran = Vec::new();
    let mut pending: Vec<usize> = (0..cases.len()).collect();
    while !pending.is_empty() {
        let mut batch = Vec::new();
        let ended = run_process(&executable, file, &cases, &pending, settings, &mut batch);
        let done: Vec<usize> = batch.iter().map(|(index, _)| *index).collect();
        ran.extend(batch);
        match ended {
            Ok(Ended::After) => pending.retain(|index| !done.contains(index)),
            Ok(Ended::AllRan | Ended::Stopped) => break,
            Err(error) => {
                for &index in pending.iter().filter(|index| !done.contains(index)) {
                    let record = failed_record(
                        file,
                        &cases[index],
                        TestStatus::Failed,
                        format!("the test program did not run: {error}"),
                    );
                    report(&record, cases[index].doc, "", settings);
                    ran.push((index, record));
                }
                break;
            }
        }
    }
    let mut records = Vec::new();
    for (index, record) in ran {
        if cases[index].doc {
            if record.passed {
                docs.passes += 1;
            } else {
                docs.failures += 1;
            }
            docs.assertions += record.assertions;
        } else {
            records.push(record);
        }
    }
    records
}

/// Assembles and builds `file`'s test program for `tests` and the unit's doc
/// tests, answering the executable and the cases it runs, or `None` when the
/// unit has nothing to run. A doc test that does not check fails here and is
/// left out of the program.
fn build(
    file: &Path,
    tests: &[TestSpec],
    settings: &Settings<'_>,
    docs: &mut DocTestFileSummary,
) -> Result<Option<(PathBuf, Vec<Case>)>> {
    let unit = crate::paths::read_entry_unit(file)?;
    let (spans, placed) = super::unit_doc_tests(&unit);
    let mut checked = Vec::new();
    for doc in &placed {
        if super::check_doc_tests(&unit, &spans, &[doc]).is_some() {
            checked.push(doc);
        } else {
            if !settings.quiet {
                outln!(
                    "  {} doc-test {} (compile)",
                    settings.style.fail(),
                    doc.doc.name
                );
            }
            docs.failures += 1;
        }
    }
    if tests.is_empty() && checked.is_empty() {
        return Ok(None);
    }
    let (source, origins) = super::with_doc_tests(&unit, &spans, &checked)
        .ok_or_else(|| anyhow!("a doc test's place in the unit is not a character boundary"))?;
    let mut cases: Vec<Case> = tests.iter().map(Case::of_test).collect();
    let functions: Vec<&str> = checked.iter().map(|doc| doc.function.as_str()).collect();
    let paths = function_paths(&source, &functions);
    for doc in &checked {
        let path = paths
            .iter()
            .find(|(name, _)| *name == doc.function)
            .map(|(_, path)| path.clone())
            .ok_or_else(|| anyhow!("doc test {} is not in the unit", doc.doc.name))?;
        cases.push(Case {
            name: doc.doc.name.clone(),
            path,
            args: None,
            returns: TestReturn::Unit,
            timeout: None,
            doc: true,
        });
    }
    let unit = test_unit(
        EntryUnit {
            source,
            entry: unit.entry,
            origins,
        },
        &cases,
    )?;
    let name = crate::paths::default_unit_name(file);
    let out = crate::cmd::native_run::cache_dir(file, "test")
        .join(crate::paths::platform_exe_name(&name, cfg!(windows)));
    crate::cmd::build::build_test_program(file, unit, &out)?;
    Ok(Some((out, cases)))
}

/// The path from the unit root of each function in `names` that `source`
/// declares, found through its inline modules.
fn function_paths(source: &str, names: &[&str]) -> Vec<(String, Vec<String>)> {
    fn walk(
        items: &[gossamer_ast::Item],
        names: &[&str],
        module: &mut Vec<String>,
        out: &mut Vec<(String, Vec<String>)>,
    ) {
        for item in items
            .iter()
            .filter(|item| gossamer_resolve::item_is_active(&item.attrs))
        {
            match &item.kind {
                gossamer_ast::ItemKind::Fn(decl) if names.contains(&decl.name.name.as_str()) => {
                    let mut path = module.clone();
                    path.push(decl.name.name.clone());
                    out.push((decl.name.name.clone(), path));
                }
                gossamer_ast::ItemKind::Mod(decl) => {
                    if let gossamer_ast::ModBody::Inline(inner) = &decl.body {
                        module.push(decl.name.name.clone());
                        walk(inner, names, module, out);
                        module.pop();
                    }
                }
                _ => {}
            }
        }
    }
    let mut map = gossamer_lex::SourceMap::new();
    let file = map.add_file("<test unit>".to_string(), source.to_string());
    let (sf, _) = gossamer_parse::parse_source_file(source, file);
    let mut out = Vec::new();
    walk(&sf.items, names, &mut Vec::new(), &mut out);
    out
}

/// How a test program run ended.
enum Ended {
    /// Every test it was given ran.
    AllRan,
    /// A failure stopped the run under `--fail-fast`.
    Stopped,
    /// The process ended, or was ended, during a test; the tests it did not
    /// reach still have to run.
    After,
}

/// One test's run as the program reported it.
struct Reported {
    panicked: Option<String>,
    result_ok: bool,
    returned: String,
    assertions: u32,
    failures: u32,
    first_failure: String,
    elapsed_ms: u128,
}

/// Starts the test program on the tests `pending` names, answering it and
/// the lines it writes to stdout and stderr, in the order written.
fn start_program(
    executable: &Path,
    pending: &[usize],
) -> Result<(std::process::Child, mpsc::Receiver<String>)> {
    let (reader, writer) = std::io::pipe()?;
    let mut command = Command::new(executable);
    command
        .args(pending.iter().map(ToString::to_string))
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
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
    let child = command
        .spawn()
        .map_err(|error| anyhow!("start {}: {error}", executable.display()))?;
    // The command holds the pipe's write ends until it is dropped, and the
    // reader sees the end of the output only once every write end is closed.
    drop(command);
    let (lines_tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });
    Ok((child, lines))
}

/// What waiting for the test program's next line came to.
enum Next {
    Line(String),
    /// The program closed its output.
    Closed,
    /// The running test overran this limit.
    Overran(Duration),
}

/// The next line of `lines`, waiting no longer than the running test's
/// timeout allows.
fn next_line(
    lines: &mpsc::Receiver<String>,
    running: Option<&(usize, Instant, Vec<String>)>,
    tests: &[Case],
    settings: &Settings<'_>,
) -> Next {
    let limit = running.and_then(|(index, started, _)| {
        timeout_of(&tests[*index], settings).map(|limit| (limit, *started))
    });
    let Some((limit, started)) = limit else {
        return lines.recv().map_or(Next::Closed, Next::Line);
    };
    match lines.recv_timeout(limit.saturating_sub(started.elapsed())) {
        Ok(line) => Next::Line(line),
        Err(mpsc::RecvTimeoutError::Disconnected) => Next::Closed,
        Err(mpsc::RecvTimeoutError::Timeout) => Next::Overran(limit),
    }
}

/// Runs the test program over `pending`, adding a record for each test it
/// reached to `records`.
fn run_process(
    executable: &Path,
    file: &Path,
    tests: &[Case],
    pending: &[usize],
    settings: &Settings<'_>,
    records: &mut Vec<(usize, TestRecord)>,
) -> Result<Ended> {
    let (mut child, lines) = start_program(executable, pending)?;
    let _child_guard = crate::child_processes::register(child.id());
    let mut current: Option<(usize, Instant, Vec<String>)> = None;
    loop {
        let line = match next_line(&lines, current.as_ref(), tests, settings) {
            Next::Line(line) => line,
            Next::Closed => break,
            Next::Overran(limit) => {
                end_process(&mut child);
                let (index, started, output) =
                    current.take().expect("only a running test overruns");
                let mut record = failed_record(
                    file,
                    &tests[index],
                    TestStatus::TimedOut,
                    format!("timeout after {}ms", limit.as_millis()),
                );
                record.elapsed_ms = started.elapsed().as_millis();
                record.timed_out = true;
                report(&record, tests[index].doc, &output.join("\n"), settings);
                records.push((index, record));
                return Ok(if settings.fail_fast {
                    Ended::Stopped
                } else {
                    Ended::After
                });
            }
        };
        let Some(event) = line.strip_prefix(MARK) else {
            match current.as_mut() {
                Some((_, _, output)) => output.push(line),
                None => outln!("{line}"),
            }
            continue;
        };
        let fields: Vec<&str> = event.split('\t').collect();
        match fields.as_slice() {
            ["start", index] => {
                let index: usize = index
                    .parse()
                    .map_err(|_| anyhow!("malformed test program line: {event}"))?;
                current = Some((index, Instant::now(), Vec::new()));
            }
            ["end", index, rest @ ..] => {
                let index: usize = index
                    .parse()
                    .map_err(|_| anyhow!("malformed test program line: {event}"))?;
                let reported = parse_end(rest)
                    .ok_or_else(|| anyhow!("malformed test program line: {event}"))?;
                let output = current
                    .take()
                    .map(|(_, _, output)| output.join("\n"))
                    .unwrap_or_default();
                let record = record_of(file, &tests[index], &reported, &output);
                report(&record, tests[index].doc, &output, settings);
                let failed = !record.passed;
                records.push((index, record));
                if settings.fail_fast && failed {
                    end_process(&mut child);
                    return Ok(Ended::Stopped);
                }
            }
            _ => return Err(anyhow!("malformed test program line: {event}")),
        }
    }
    let status = child.wait()?;
    let Some((index, started, output)) = current else {
        if status.success() {
            return Ok(Ended::AllRan);
        }
        return Err(anyhow!("it exited with {status} before its first test"));
    };
    let mut record = failed_record(
        file,
        &tests[index],
        TestStatus::Panicked,
        format!("the test program ended during the test: {status}"),
    );
    record.elapsed_ms = started.elapsed().as_millis();
    report(&record, tests[index].doc, &output.join("\n"), settings);
    records.push((index, record));
    Ok(if settings.fail_fast {
        Ended::Stopped
    } else {
        Ended::After
    })
}

fn timeout_of(test: &Case, settings: &Settings<'_>) -> Option<Duration> {
    test.timeout.or(settings.default_timeout)
}

/// Ends the test program and every process it started.
fn end_process(child: &mut std::process::Child) {
    let _ = gossamer_std::process::send_group_term(i64::from(child.id()));
    let _ = child.kill();
    let _ = child.wait();
}

/// Reads the fields after an end line's index: how the test ended, whether
/// it answered `Ok`, the tally, the time, the first recorded failure, and
/// the panic or `Err` text.
fn parse_end(fields: &[&str]) -> Option<Reported> {
    let [
        kind,
        result_ok,
        assertions,
        failures,
        elapsed_ms,
        first_failure,
        message,
    ] = fields
    else {
        return None;
    };
    let message = unescape(message);
    Some(Reported {
        panicked: (*kind == "panic").then(|| message.clone()),
        result_ok: *result_ok == "true",
        returned: message,
        assertions: assertions.parse().ok()?,
        failures: failures.parse().ok()?,
        first_failure: unescape(first_failure),
        elapsed_ms: elapsed_ms.parse().ok()?,
    })
}

/// Undoes the escaping the test program applies to text on a line.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn record_of(file: &Path, test: &Case, reported: &Reported, output: &str) -> TestRecord {
    if test.doc {
        return doc_record_of(file, test, reported, output);
    }
    let returned_err =
        (reported.panicked.is_none() && test.returns == TestReturn::Result && !reported.result_ok)
            .then_some(reported.returned.as_str());
    let answered_ok = test.returns == TestReturn::Result && reported.result_ok;
    let asserted_nothing = reported.assertions == 0
        && reported.panicked.is_none()
        && returned_err.is_none()
        && reported.failures == 0
        && !answered_ok;
    let passed = reported.panicked.is_none()
        && returned_err.is_none()
        && reported.failures == 0
        && !asserted_nothing;
    let status = if passed {
        TestStatus::Passed
    } else if reported.panicked.is_some() {
        TestStatus::Panicked
    } else {
        TestStatus::Failed
    };
    let failure_message = (!passed).then(|| {
        let reason = failure_reason(&Verdict {
            panicked: reported.panicked.as_deref(),
            returned_err,
            failures: reported.failures,
            first_failure: (!reported.first_failure.is_empty())
                .then_some(reported.first_failure.as_str()),
            asserted_nothing,
        });
        with_output(reason, output)
    });
    TestRecord {
        file: file.to_string_lossy().into_owned(),
        name: test.name.clone(),
        passed,
        elapsed_ms: reported.elapsed_ms,
        failure_message,
        assertions: reported.assertions,
        timed_out: false,
        status,
    }
}

/// A doc test's outcome, judged as the VM run judges one: it fails by
/// panicking or by a recorded check, and needs no assertion to pass.
fn doc_record_of(file: &Path, test: &Case, reported: &Reported, output: &str) -> TestRecord {
    let reason = match &reported.panicked {
        Some(message) => Some(format!("panic: {message}")),
        None if reported.failures > 0 => Some(if reported.first_failure.is_empty() {
            format!("{} check(s) failed", reported.failures)
        } else {
            reported.first_failure.clone()
        }),
        None => None,
    };
    TestRecord {
        file: file.to_string_lossy().into_owned(),
        name: test.name.clone(),
        passed: reason.is_none(),
        elapsed_ms: reported.elapsed_ms,
        assertions: reported.assertions,
        timed_out: false,
        status: match (&reason, &reported.panicked) {
            (None, _) => TestStatus::Passed,
            (Some(_), Some(_)) => TestStatus::Panicked,
            (Some(_), None) => TestStatus::Failed,
        },
        failure_message: reason.map(|reason| with_output(reason, output)),
    }
}

fn failed_record(file: &Path, test: &Case, status: TestStatus, reason: String) -> TestRecord {
    TestRecord {
        file: file.to_string_lossy().into_owned(),
        name: test.name.clone(),
        passed: false,
        elapsed_ms: 0,
        failure_message: Some(reason),
        assertions: 0,
        timed_out: false,
        status,
    }
}

fn with_output(reason: String, output: &str) -> String {
    if output.is_empty() {
        reason
    } else {
        format!("{reason}\n{output}")
    }
}

/// Prints a test's outcome as the VM run prints an isolated test's: the
/// output of a passing test before its line, a failure's within its reason.
fn report(record: &TestRecord, doc: bool, output: &str, settings: &Settings<'_>) {
    if settings.quiet {
        return;
    }
    let style = settings.style;
    if doc {
        if !output.is_empty() {
            outln!("{output}");
        }
        match record.failure_message.as_deref() {
            None => outln!("  {} doc-test {}", style.pass(), record.name),
            Some(reason) => outln!("  {} doc-test {}: {reason}", style.fail(), record.name),
        }
        return;
    }
    if record.passed {
        if !output.is_empty() {
            outln!("{output}");
        }
        let summary = assertion_elapsed_summary(record.assertions, record.elapsed_ms);
        outln!("  {} {} {}", style.pass(), record.name, style.dim(&summary));
    } else {
        let message = record.failure_message.as_deref().unwrap_or("failed");
        let message = if record.timed_out {
            with_output(message.to_string(), output)
        } else {
            message.to_string()
        };
        outln!("  {} {}: {}", style.fail(), record.name, message);
    }
}

/// `unit` with its `main` renamed and the generated module that runs
/// `tests` appended, with a `main` that starts it.
fn test_unit(mut unit: EntryUnit, tests: &[Case]) -> Result<EntryUnit> {
    let edits = main_renames(&unit.source)?;
    for &offset in edits.iter().rev() {
        let at = offset as usize;
        unit.source
            .replace_range(at..at + "main".len(), PROGRAM_MAIN);
    }
    unit.origins = shifted_origins(&unit.origins, &edits)?;
    unit.source.push_str(&harness_source(tests));
    Ok(unit)
}

/// `origins` over the source after `main` at each of `edits` became
/// [`PROGRAM_MAIN`]. A region holding a renamed name splits after it, so the
/// text that follows still maps to the bytes it was read from.
fn shifted_origins(
    origins: &[gossamer_pkg::bundle::BundledSpan],
    edits: &[u32],
) -> Result<Vec<gossamer_pkg::bundle::BundledSpan>> {
    let old = u32::try_from("main".len())?;
    let grown = u32::try_from(PROGRAM_MAIN.len())? - old;
    let shift = |position: u32| {
        let before = edits.iter().filter(|&&offset| offset < position).count();
        position + u32::try_from(before).unwrap_or(u32::MAX) * grown
    };
    let mut out = Vec::with_capacity(origins.len());
    for span in origins {
        let mut piece_start = span.start;
        for &offset in edits
            .iter()
            .filter(|&&offset| offset >= span.start && offset + old < span.end)
        {
            out.push(gossamer_pkg::bundle::BundledSpan {
                start: shift(piece_start),
                end: shift(offset) + old + grown,
                origin: span.origin.clone(),
                origin_start: span.origin_start + (piece_start - span.start),
            });
            piece_start = offset + old;
        }
        out.push(gossamer_pkg::bundle::BundledSpan {
            start: shift(piece_start),
            end: shift(span.end),
            origin: span.origin.clone(),
            origin_start: span.origin_start + (piece_start - span.start),
        });
    }
    Ok(out)
}

/// Byte offsets, ascending, of every spelling of the unit root's `fn main`
/// in `source`: its declaration's name and each path that resolves to it.
fn main_renames(source: &str) -> Result<Vec<u32>> {
    let mut map = gossamer_lex::SourceMap::new();
    let file = map.add_file("<test unit>".to_string(), source.to_string());
    let (sf, _) = gossamer_parse::parse_source_file(source, file);
    let Some((item, decl_span)) = sf.items.iter().find_map(|item| match &item.kind {
        gossamer_ast::ItemKind::Fn(decl)
            if decl.name.name == "main" && gossamer_resolve::item_is_active(&item.attrs) =>
        {
            Some((item, item.span))
        }
        _ => None,
    }) else {
        return Ok(Vec::new());
    };
    let declared = name_offset(source, decl_span.start, decl_span.end, "fn")
        .ok_or_else(|| anyhow!("the unit's `fn main` has no name to rename"))?;
    let (resolutions, _) = gossamer_resolve::resolve_source_file(&sf);
    let Some(main_def) = resolutions.definition_of(item.id) else {
        return Ok(vec![declared]);
    };
    let mut finder = MainPaths {
        resolutions: &resolutions,
        main_def,
        source,
        found: vec![declared],
    };
    finder.visit_source_file(&sf);
    let mut found = finder.found;
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

/// The offset of `main` after the keyword `keyword` within `start..end`, or
/// the last `main` there when `keyword` is empty.
fn name_offset(source: &str, start: u32, end: u32, keyword: &str) -> Option<u32> {
    let text = source.get(start as usize..end as usize)?;
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let found = if keyword.is_empty() {
        text.rmatch_indices("main")
            .find(|(at, _)| {
                !text[..*at].ends_with(is_ident) && !text[at + 4..].starts_with(is_ident)
            })
            .map(|(at, _)| at)
    } else {
        text.match_indices(keyword).find_map(|(at, _)| {
            let after = &text[at + keyword.len()..];
            let name = after.trim_start();
            (!text[..at].ends_with(is_ident)
                && after.starts_with(char::is_whitespace)
                && name.starts_with("main")
                && !name[4..].starts_with(is_ident))
            .then(|| at + keyword.len() + (after.len() - name.len()))
        })
    }?;
    u32::try_from(found).ok().map(|at| start + at)
}

/// Collects the offsets of paths that resolve to the unit's `main`.
struct MainPaths<'a> {
    resolutions: &'a gossamer_resolve::Resolutions,
    main_def: gossamer_resolve::DefId,
    source: &'a str,
    found: Vec<u32>,
}

impl Visitor for MainPaths<'_> {
    fn visit_expr(&mut self, expr: &gossamer_ast::Expr) {
        if let gossamer_ast::ExprKind::Path(_) = &expr.kind
            && matches!(
                self.resolutions.get(expr.id),
                Some(gossamer_resolve::Resolution::Def { def, .. }) if def == self.main_def
            )
            && let Some(at) = name_offset(self.source, expr.span.start, expr.span.end, "")
        {
            self.found.push(at);
        }
        walk_expr(self, expr);
    }
}

/// The generated module that runs the tests its arguments name, by index
/// into `tests`, and the `main` that starts it.
fn harness_source(tests: &[Case]) -> String {
    let mut out = String::from(
        "\n\nmod __gos_test_harness {\n    use std::{env, io, time}\n\n\
         fn __gos_test_escape(text: String) -> String {\n        \
         text.replace(\"\\\\\", \"\\\\\\\\\").replace(\"\\n\", \"\\\\n\").replace(\"\\t\", \"\\\\t\")\n    }\n",
    );
    for (index, test) in tests.iter().enumerate() {
        let mut path = vec!["crate".to_string()];
        path.extend(test.path.iter().cloned());
        let call = format!(
            "{}({})",
            path.join("::"),
            test.args.as_deref().unwrap_or("")
        );
        let body = match test.returns {
            TestReturn::Unit => format!("{call}\n        (false, \"\")"),
            TestReturn::Result => format!(
                "match {call} {{\n            Ok(_) => (true, \"\")\n            \
                 Err(e) => (false, f\"{{e}}\")\n        }}"
            ),
            TestReturn::Other => format!("let _ = {call}\n        (false, \"\")"),
        };
        out.push_str(&format!(
            "\n    fn __gos_test_case_{index}() -> (bool, String) {{\n        {body}\n    }}\n"
        ));
    }
    out.push_str(
        "\n    fn __gos_test_dispatch(index: i64) -> (bool, String) {\n        match index {\n",
    );
    for index in 0..tests.len() {
        out.push_str(&format!(
            "            {index} => __gos_test_case_{index}()\n"
        ));
    }
    out.push_str(
        "            _ => (false, \"\")\n        }\n    }\n\n\
         pub fn __gos_test_main() {\n        \
         for arg in env::args() {\n            \
         let Some(index) = arg.to_i64() else { continue }\n            \
         let _ = io::stdout().flush()\n            \
         eprintln(f\"\\u{1}gostest\\tstart\\t{index}\")\n            \
         let _ = __gos_test_take_tally()\n            \
         let started = time::Instant::now()\n            \
         let handle = spawn(|| __gos_test_dispatch(index))\n            \
         let joined = handle.join()\n            \
         let elapsed = started.elapsed().as_millis()\n            \
         let assertions, failures, first = __gos_test_take_tally()\n            \
         let first = __gos_test_escape(first)\n            \
         let _ = io::stdout().flush()\n            \
         match joined {\n                \
         Ok((result_ok, err)) => eprintln(f\"\\u{1}gostest\\tend\\t{index}\\tok\\t{result_ok}\\t{assertions}\\t{failures}\\t{elapsed}\\t{first}\\t{__gos_test_escape(err)}\")\n                \
         Err(message) => eprintln(f\"\\u{1}gostest\\tend\\t{index}\\tpanic\\tfalse\\t{assertions}\\t{failures}\\t{elapsed}\\t{first}\\t{__gos_test_escape(message)}\")\n            \
         }\n        }\n    }\n}\n\n\
         fn main() {\n    __gos_test_harness::__gos_test_main()\n}\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gossamer_pkg::bundle::BundledSpan;

    use super::{main_renames, name_offset, shifted_origins, unescape};

    #[test]
    fn a_line_escape_reads_back_as_the_text_written() {
        assert_eq!(unescape("a\\nb\\tc\\\\d"), "a\nb\tc\\d");
        assert_eq!(unescape("plain"), "plain");
    }

    #[test]
    fn main_is_found_as_declared_and_as_called() {
        let source =
            "fn main() {\n    println(1)\n}\n\nfn again() {\n    main()\n}\n\nfn mainly() {}\n";
        let found = main_renames(source).expect("parses");
        let at: Vec<&str> = found
            .iter()
            .map(|&offset| &source[offset as usize..offset as usize + 4])
            .collect();
        assert_eq!(at, ["main", "main"]);
        assert_eq!(found[0], 3);
    }

    #[test]
    fn a_unit_without_main_renames_nothing() {
        assert!(
            main_renames("pub fn double(n: i64) -> i64 { n * 2 }\n")
                .expect("parses")
                .is_empty()
        );
        assert_eq!(name_offset("fn mainline()", 0, 13, "fn"), None);
    }

    #[test]
    fn a_region_holding_a_renamed_main_splits_after_it() {
        let origin = PathBuf::from("src/main.gos");
        let spans = [BundledSpan {
            start: 0,
            end: 20,
            origin: origin.clone(),
            origin_start: 0,
        }];
        let shifted = shifted_origins(&spans, &[3]).expect("shifts");
        let grown = super::PROGRAM_MAIN.len() as u32 - 4;
        assert_eq!(shifted.len(), 2);
        assert_eq!(
            (shifted[0].start, shifted[0].end, shifted[0].origin_start),
            (0, 7 + grown, 0)
        );
        assert_eq!(
            (shifted[1].start, shifted[1].end, shifted[1].origin_start),
            (7 + grown, 20 + grown, 7)
        );
    }
}
