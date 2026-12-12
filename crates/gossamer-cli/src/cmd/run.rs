//! `gos run [PATH]` - execute a program.
//!
//! A program runs on the bytecode VM and its JIT, which start it without
//! building anything. `--native` runs it as its native executable instead
//! (see [`native_run`]), falling back to the VM on a host that cannot build
//! native code.
//!
//! [`native_run`]: crate::cmd::native_run

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use crate::cmd::native_run::NotNative;
use crate::loaders::{load_and_check_with_sf, profile_rss_stage};

static REPORT_TIMINGS: AtomicBool = AtomicBool::new(false);

/// Makes the next run print its pre-`main` phase timings on stderr.
pub(crate) fn report_timings() {
    REPORT_TIMINGS.store(true, Ordering::Relaxed);
}

/// The line `--timings` prints just before `main` runs.
fn timings_line(prepare: Duration, reused: bool, check: Duration, load: Duration) -> String {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    format!(
        "timings: prepare {:.2}ms{}, check {:.2}ms, load {:.2}ms, total {:.2}ms before main",
        ms(prepare),
        if reused { " (cached)" } else { "" },
        ms(check),
        ms(load),
        ms(prepare + check + load),
    )
}

/// Runs a source file through the bytecode VM, or natively when `native`
/// asks for it, on the process main thread, where a native build runs `main`
/// too.
pub(crate) fn dispatch(
    path: Option<PathBuf>,
    bin: Option<&str>,
    args: &[String],
    native: bool,
) -> Result<()> {
    let resolved = crate::paths::resolve_program_entry(path, bin)?;
    crate::cmd::on_main_thread(|| run_file(&resolved, args, native))
}

fn run_file(file: &Path, forwarded: &[String], native: bool) -> Result<()> {
    let file_label = file.to_string_lossy();
    let unit = crate::paths::read_entry_unit(file)?;
    if native {
        match crate::cmd::native_run::run(file, &unit.source, &file_label, forwarded)? {
            NotNative::Library => {}
            NotNative::Unavailable(reason) => {
                eprintln!("note: running on the VM: {reason}");
            }
        }
    }
    run_source_on_vm(
        &unit.source,
        &file_label,
        forwarded,
        Some((unit.entry.as_path(), unit.origins.as_slice())),
    )
}

/// Refuses a unit without `main`: a library checks, and `gos build` compiles
/// it, but a run has nowhere to start.
fn require_main(sf: &gossamer_ast::SourceFile, file_label: &str) -> Result<()> {
    let declares_main = sf.items.iter().any(
        |item| matches!(&item.kind, gossamer_ast::ItemKind::Fn(decl) if decl.name.name == "main"),
    );
    if !declares_main {
        bail!("{file_label} declares no `fn main` to run; `gos build` compiles it as a library");
    }
    Ok(())
}

/// Executes inline source passed through `gos -e` or `gos --eval`.
pub(crate) fn command(source: String) -> Result<()> {
    crate::cmd::on_main_thread(|| run_source_on_vm(&source, "<command>", &[], None))
}

/// Runs the loaded program's `main` inside the root cohort, ending the
/// process at once when `main` called `process::exit`.
fn run_main(
    vm: &mut gossamer_interp::Vm,
) -> gossamer_interp::RuntimeResult<gossamer_interp::Value> {
    // `main` runs inside the root cohort, so every `spawn` has a cohort
    // to belong to: no goroutine outlives the program, and a child's
    // failure that nothing reads is reported instead of vanishing.
    gossamer_interp::open_root_cohort();
    // A fault raised inside a JIT-compiled body exits through the runtime,
    // which reports the host's frames through this window.
    let r = vm.with_active_trace(|| {
        let r = vm.call("main", Vec::new());
        // Cleanups `main`'s last releases queued run as it ends, or as an
        // exit leaves it.
        if r.is_ok()
            || r.as_ref()
                .err()
                .and_then(gossamer_interp::exit_status)
                .is_some()
        {
            gossamer_interp::run_pending_cleanups(vm);
        }
        r
    });
    profile_rss_stage("execution_complete");
    // `process::exit` has unwound `main`, running its deferred expressions;
    // the program ends now, without waiting on goroutines still running.
    if let Some(code) = r.as_ref().err().and_then(gossamer_interp::exit_status) {
        gossamer_interp::flush_runtime_stdout();
        vm.with_active_trace(gossamer_interp::run_exit_hooks);
        gossamer_interp::flush_runtime_stdout();
        gossamer_runtime::c_abi::rc::report_live_at_exit();
        std::process::exit(code);
    }
    r
}

fn run_source_on_vm(
    user_source: &str,
    file_label: &str,
    forwarded: &[String],
    origins: Option<(&Path, &[gossamer_pkg::bundle::BundledSpan])>,
) -> Result<()> {
    // Autoderive synthesizes the derives and serde entry points, and the
    // comptime fold evaluates `comptime { ... }` / `comptime fn` calls now
    // and splices their result literals in, so the VM compiles a constant
    // identical to what the compiled tiers see.
    let started = Instant::now();
    let prepared = crate::unit_cache::prepare(
        user_source,
        file_label,
        origins.map_or(&[][..], |(_, spans)| spans),
    );
    let prepare_time = started.elapsed();
    if let Some(err) = prepared.fold_error {
        return Err(err);
    }
    let generated_len = prepared.generated_len;
    let program = prepared.program;
    let source = prepared.source;
    profile_rss_stage("source_prepared");
    let mut map = gossamer_lex::SourceMap::new();
    let file_id = map.add_file(file_label, source);
    let entry = origins.map_or(Path::new(file_label), |(entry, _)| entry);
    crate::paths::register_unit_origins(&mut map, file_id, entry, &prepared.origins);
    crate::paths::register_generated_tail(&mut map, file_id, generated_len);
    // Static checks always run first. A program with parse / resolve /
    // type errors has no business reaching the VM - execution would
    // either crash or produce unsound output.
    let check_started = Instant::now();
    let (program, sf, tcx) = load_and_check_with_sf(map.source(file_id), file_id, &map, program)?;
    let check_time = check_started.elapsed();
    require_main(&sf, file_label)?;
    drop(sf);
    gossamer_interp::set_program_name(file_label);
    gossamer_interp::set_program_args(forwarded);
    gossamer_interp::reset_lazy_iterator_state();
    let mut vm = gossamer_interp::Vm::new();
    // The bytecode compiler resolves expression spans into compact chunk-local
    // locations during load. The full source map can then be released before
    // execution, preserving the old frontend/runtime peak-memory boundary.
    vm.set_source_map(Arc::new(map));
    // Running a program enters it at `main` and nowhere else, so the
    // promotion snapshot covers what `main` reaches and leaves the rest.
    vm.set_entry_points(&["main".to_string()]);
    profile_rss_stage("vm_created");
    // `load` consumes `tcx` (moves the interner into the JIT snapshot).
    let load_started = Instant::now();
    vm.load(&program, tcx, true)
        .map_err(|err| anyhow!("vm load failed: {err}"))?;
    if REPORT_TIMINGS.load(Ordering::Relaxed) {
        eprintln!(
            "{}",
            timings_line(
                prepare_time,
                prepared.reused,
                check_time,
                load_started.elapsed()
            )
        );
    }
    vm.clear_source_map();
    profile_rss_stage("vm_loaded");
    drop(program);
    // The front end's working set is dead once the VM holds its chunks; its
    // pages go back to the kernel before the program runs, not when the
    // allocator next reuses them.
    gossamer_runtime::collect_process_allocator(true);
    profile_rss_stage("frontend_released");
    let r = run_main(&mut vm);
    // The call stack a fault reports is read before an exit hook runs on it.
    let fault_trace = r
        .as_ref()
        .err()
        .map(|_| crate::cmd::traceback::render_call_stack(&vm.call_stack_frames()));
    vm.release_jit_prelude();
    gossamer_interp::close_root_cohort();
    gossamer_interp::join_outstanding_goroutines();
    gossamer_interp::flush_runtime_stdout();
    // A stack overflow is a fault, not a failed command: the compiled tiers
    // raise it through the same path as a panic and exit 101, so the VM does
    // too rather than reporting it as a non-zero command result. As there,
    // a panic hook sees the fault before the exit hooks run.
    let fault = r.as_ref().err().filter(|err| {
        gossamer_interp::is_panic_error(err)
            || gossamer_interp::is_stack_overflow(err)
            || gossamer_interp::is_foreign_fault(err)
    });
    let hooked =
        fault.is_some_and(|err| vm.invoke_panic_hook(&gossamer_interp::panic_message(err)));
    vm.with_active_trace(gossamer_interp::run_exit_hooks);
    gossamer_runtime::c_abi::rc::report_live_at_exit();
    match r {
        Ok(val) => {
            // An entry point returning `Err(e)` - an explicit `fn main() ->
            // Result<..>`, or the implicit `?`-desugared top-level main -
            // reports the error's Display (the colon-joined cause chain) to
            // stderr and exits nonzero, matching the native tier's
            // `gos_rt_main_exit_code_err`. Previously the return value was
            // discarded, so the error was silent and the exit code was 0.
            if let gossamer_interp::Value::Variant(inner) = &val
                && inner.name == "Err"
            {
                if let Some(payload) = inner.fields.first() {
                    eprintln!("{payload}");
                }
                std::process::exit(1);
            }
            Ok(())
        }
        Err(err) => {
            let trace = fault_trace.unwrap_or_default();
            if gossamer_interp::is_panic_error(&err)
                || gossamer_interp::is_stack_overflow(&err)
                || gossamer_interp::is_foreign_fault(&err)
            {
                // A user hook replaces the default report; either way a
                // main-goroutine panic exits with the pinned code 101
                // (Rust parity - scripts depend on it).
                if !hooked {
                    // Everything the program printed belongs ahead of the
                    // report, and the report itself opens with the code, the
                    // way the compiled tiers write it.
                    gossamer_interp::flush_runtime_stdout();
                    eprintln!("{err}{trace}");
                }
                gossamer_interp::flush_runtime_stdout();
                std::process::exit(101);
            }
            Err(anyhow!("runtime error: {err}{trace}"))
        }
    }
}
