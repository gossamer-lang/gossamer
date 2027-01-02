//! `gos build [PATH]` - emit a linked native executable.
//!
//! LLVM is the canonical native codegen backend. `gos build`
//! (debug) and `gos build --release` both lower MIR to LLVM IR.
//! The Cranelift backend is no longer a `gos build` target -
//! `gossamer-codegen-cranelift` is retained solely for the
//! in-process JIT used by `gossamer-interp` to compile hot
//! bytecode bodies. Any MIR shape the LLVM lowerer refuses
//! produces a hard `gos build` failure: a per-function
//! mixed backend object would silently introduce ABI divergence
//! between the JIT and the AOT path, so the CLI enables strict LLVM
//! lowering before invoking the driver.
//!
//! Two opt levels are exposed:
//!
//! - `gos build` (no `--release`): the checked debug MIR pipeline followed by
//!   LLVM's `O1` optimization pipeline and `llc -O0` codegen.
//! - `gos build --release`: the release MIR pipeline followed by
//!   integrated Clang `-O3` codegen with the audited target flags.
//!   PGO and `GOS_LLVM_SPLIT_TOOLS=1` retain the explicit `opt` plus
//!   `llc` pipeline when separate pass control is required.
//!
//! The driver crate's profile-aware frontend entry is the single dispatch
//! point; the selected build profile controls MIR and LLVM optimization.
//!
//! Native builds run the linked artifact through `cc` (POSIX) or
//! `rust-lld -flavor link` (Windows MSVC). A non-host `--target`
//! cross-builds through the same pipeline: it selects the target's
//! runtime archive and a target-appropriate linker - the conventional
//! GNU cross driver for a same-OS Linux cross, or rustup's `ld.lld`
//! for the host-agnostic static-musl path and OS-crossing ELF links.
//! Only `*-linux-*` targets cross-build; producing a foreign Mach-O
//! or PE needs an external SDK this toolchain does not bundle.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use gossamer_abi::target::{Env, Os, Target};
use gossamer_pkg::manifest::WindowsSubsystem;

use crate::loaders::profile_rss_stage;

mod c_header;
mod library;
mod size_report;
mod symbols;
use crate::main_stack::WINDOWS_MAIN_STACK_RESERVE;
use crate::paths::{
    EntryUnit, default_unit_name, platform_exe_name, read_entry_unit, resolve_output_path,
};

/// User-selected native-build options collected at the CLI boundary.
pub(crate) struct BuildRequest<'a> {
    pub(crate) path: Option<PathBuf>,
    /// The `[[bin]]` program to build, by name; every one when `None`.
    pub(crate) bin: Option<&'a str>,
    pub(crate) target: Option<&'a str>,
    pub(crate) link: LinkOptions,
    pub(crate) out_dir: Option<PathBuf>,
    pub(crate) timings: bool,
    /// Print the selected profile and target-sensitive optimization plan.
    pub(crate) explain_profile: bool,
    /// Name each function uniqueness inference removed RC traffic from.
    pub(crate) uniqueness_report: bool,
    /// What the build is for.
    pub(crate) purpose: Purpose,
}

/// What a build is for, which decides what it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// `gos build`, which names the executable it made.
    Build,
    /// A build `gos run` starts: stdout belongs to the program, and a
    /// program that does not check is refused a run.
    Run,
    /// The test program `gos test --native` builds, which reports through
    /// the tests it runs.
    Test,
}

/// Set on a build `gos run` starts, which builds for the run.
pub(crate) const RUN_BUILD: &str = "GOS_RUN_BUILD";

/// The file a build for a run writes the program's warnings to, so each run
/// of the executable prints them.
pub(crate) const RUN_WARNINGS: &str = "GOS_RUN_WARNINGS";

impl Purpose {
    /// The purpose of the build this process makes.
    pub(crate) fn of_this_build() -> Self {
        if std::env::var_os(RUN_BUILD).is_some() {
            Self::Run
        } else {
            Self::Build
        }
    }

    /// What a build refuses when the program does not check.
    fn refusal(self) -> &'static str {
        match self {
            Self::Build => "refusing to build",
            Self::Run => "refusing to execute",
            Self::Test => "refusing to test",
        }
    }
}

/// `gos build` dispatcher: walks the project root for a default
/// entry point when no path is supplied.
pub(crate) fn dispatch(mut request: BuildRequest<'_>) -> Result<()> {
    if request.uniqueness_report {
        gossamer_mir::enable_uniqueness_report();
    }
    for entry in crate::paths::resolve_build_entries(request.path.take(), request.bin)? {
        crate::binding_dispatch::install_for_entry(&entry)?;
        request.link.windows_subsystem = windows_subsystem(&entry);
        run(&entry, &request)?;
    }
    Ok(())
}

/// Per-build link options assembled at the dispatch boundary and
/// passed through `try_native_build` → `link_posix` /
/// `link_windows_msvc`. Centralising these here keeps the
/// link-strategy decision in one place.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LinkOptions {
    /// True for `gos build --release` (LLVM `-O3`); drives static
    /// linking, strip, gc-sections.
    pub(crate) release: bool,
    /// True when the user passed `-g`. Suppresses strip; everything
    /// else stays the same.
    pub(crate) debug_info: bool,
    /// Which runtime the program links: [`RuntimeBuild::FramePointers`] when
    /// the user passed `--frame-pointers`. A project's `frame-pointers`
    /// setting asks for the same (see [`wants_frame_pointers`]).
    pub(crate) runtime: RuntimeBuild,
    /// True when the user passed `--dynamic`. Forces the legacy
    /// dynamic-glibc link path even on Linux release builds.
    pub(crate) dynamic: bool,
    /// The PE subsystem a Windows executable declares, from the
    /// project's `windows-subsystem`.
    pub(crate) windows_subsystem: WindowsSubsystem,
    /// What the link prints about the executable besides its size.
    pub(crate) report: ArtifactReport,
}

/// The runtime archive a native program links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeBuild {
    /// The archive the toolchain ships, which leaves the frame-pointer
    /// register to code.
    Shipped,
    /// One built from the toolchain's sources with frame pointers, so CPU and
    /// heap profiles follow stacks through runtime code.
    FramePointers,
}

/// What a link prints about the executable it wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArtifactReport {
    /// Only the one-line summary.
    Summary,
    /// The summary and, before it, what each part of the executable costs
    /// (`--size-report`).
    Sizes,
}

impl LinkOptions {
    /// On Linux release builds, prefer the static-musl link when the
    /// rustup target is installed and the user did not opt out. The
    /// `MUSL_RUNTIME_LIB` bake records musl availability at CLI build
    /// time; [`musl_runtime_available`] re-checks at link time so a
    /// removed-since-build musl target degrades to the gnu link instead
    /// of failing.
    ///
    /// An instrumented build (`GOS_PGO_COLLECT`) links against glibc: the
    /// compiler-rt profile runtime LLVM ships is built for it.
    fn want_static_musl(self) -> bool {
        self.release
            && !self.dynamic
            && cfg!(target_os = "linux")
            && pgo_link_config().collect_path.is_none()
            && musl_runtime_available()
    }

    /// Whether to strip symbols from the linked binary. Enabled
    /// unless the user explicitly requested debug info via `-g`.
    fn want_strip(self) -> bool {
        !self.debug_info
    }
}

/// Whether the program at `input` links Rust bindings, its own or a
/// dependency's.
fn links_rust_bindings(input: &Path) -> bool {
    crate::paths::project_context_for_entry(input)
        .binding_manifest()
        .is_some_and(|manifest| manifest.is_ok_and(|m| !m.rust_bindings.is_empty()))
}

/// Explicit Apple linker optimization level for a profile, which only
/// ld-prime takes. Kept pure so Linux tests cover the macOS plan without
/// requiring an Apple linker.
fn macos_link_optimisation_flag(opts: LinkOptions, linker: AppleLinker) -> Option<&'static str> {
    match linker {
        AppleLinker::Prime => Some(if opts.release { "-Wl,-O1" } else { "-Wl,-O0" }),
        AppleLinker::Other => None,
    }
}

/// The generation of Apple's linker, which decides the options it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppleLinker {
    /// ld-prime, Xcode 15's linker and later, which takes `-O0` / `-O1`.
    Prime,
    /// The classic ld64 of Xcode 14 and earlier, which rejects `-O`, or a
    /// linker that does not say which it is.
    Other,
}

impl AppleLinker {
    /// The linker whose `ld -v` report is `version`: ld-prime names its
    /// project `ld-<version>`, the classic linker `ld64-<version>`.
    fn from_version(version: &str) -> Self {
        let project = version
            .split_whitespace()
            .find_map(|word| word.strip_prefix("PROJECT:"));
        match project {
            Some(project) if project.starts_with("ld-") => Self::Prime,
            _ => Self::Other,
        }
    }

    /// The linker the C driver `cc` runs, asked once per process.
    fn of(cc: &str) -> Self {
        static FOUND: std::sync::OnceLock<AppleLinker> = std::sync::OnceLock::new();
        *FOUND.get_or_init(|| {
            let Ok(found) = std::process::Command::new(cc)
                .arg("-print-prog-name=ld")
                .stdin(std::process::Stdio::null())
                .output()
            else {
                return Self::Other;
            };
            let ld = String::from_utf8_lossy(&found.stdout).trim().to_string();
            let Ok(report) = std::process::Command::new(if ld.is_empty() { "ld" } else { &ld })
                .arg("-v")
                .stdin(std::process::Stdio::null())
                .output()
            else {
                return Self::Other;
            };
            // ld64 writes its version to stderr; read both streams.
            Self::from_version(&format!(
                "{} {}",
                String::from_utf8_lossy(&report.stdout),
                String::from_utf8_lossy(&report.stderr)
            ))
        })
    }
}

/// The C compiler driver that links a host program: `GOS_CC` when set, as
/// for the native sources a package compiles, then `CC`, then `cc`.
pub(crate) fn host_c_driver() -> String {
    c_driver_from(std::env::var("GOS_CC").ok(), std::env::var("CC").ok())
}

fn c_driver_from(gos_cc: Option<String>, cc: Option<String>) -> String {
    gos_cc
        .filter(|cc| !cc.is_empty())
        .or(cc.filter(|cc| !cc.is_empty()))
        .unwrap_or_else(|| "cc".to_string())
}

/// The PE subsystem the project around `entry` declares; `console` outside
/// a project.
fn windows_subsystem(entry: &Path) -> WindowsSubsystem {
    crate::paths::project_context_for_entry(entry)
        .manifest_result()
        .and_then(std::result::Result::ok)
        .map_or(WindowsSubsystem::Console, |m| m.project.windows_subsystem)
}

/// The lld-link flags that declare the PE subsystem. A windowed program
/// keeps `main` as its entry, which `/SUBSYSTEM:WINDOWS` alone would
/// replace with `WinMain`.
#[cfg(any(windows, test))]
fn windows_subsystem_flags(subsystem: WindowsSubsystem) -> &'static [&'static str] {
    match subsystem {
        WindowsSubsystem::Console => &["/SUBSYSTEM:CONSOLE"],
        WindowsSubsystem::Windows => &["/SUBSYSTEM:WINDOWS", "/ENTRY:mainCRTStartup"],
    }
}

/// The mingw `cc` flags that declare the PE subsystem; mingw-w64's
/// windowed startup still calls `main`.
fn mingw_subsystem_flags(subsystem: WindowsSubsystem) -> &'static [&'static str] {
    match subsystem {
        WindowsSubsystem::Console => &[],
        WindowsSubsystem::Windows => &["-Wl,--subsystem,windows"],
    }
}

/// The mingw `cc` spelling of [`WINDOWS_MAIN_STACK_RESERVE`].
fn mingw_stack_reserve_flag() -> String {
    format!("-Wl,--stack,{WINDOWS_MAIN_STACK_RESERVE}")
}

/// The lld-link spelling of [`WINDOWS_MAIN_STACK_RESERVE`].
#[cfg(any(windows, test))]
fn windows_stack_reserve_flag() -> String {
    format!("/STACK:{WINDOWS_MAIN_STACK_RESERVE}")
}

/// Explicit MSVC/lld-link optimization settings for a profile. Keeping these
/// out of the `#[cfg(windows)]` function prevents Windows-only policy drift.
#[cfg(any(windows, test))]
fn windows_link_optimisation_flags(opts: LinkOptions) -> &'static [&'static str] {
    if opts.release {
        &["/OPT:REF", "/OPT:ICF", "/INCREMENTAL:NO"]
    } else {
        &["/OPT:NOREF", "/OPT:NOICF"]
    }
}

/// Extra mingw `cc` flags for `--reproducible`. GNU ld stamps a PE with the
/// current time exactly as lld-link does; `--no-insert-timestamp` is its
/// spelling of the same guarantee. PE targets only - ELF and Mach-O links
/// reject the option and need no equivalent.
fn mingw_reproducible_link_flags(reproducible: bool) -> &'static [&'static str] {
    if reproducible {
        &["-Wl,--no-insert-timestamp"]
    } else {
        &[]
    }
}

/// Extra lld-link flags for `--reproducible`. A PE header carries a
/// wall-clock timestamp, so two links of identical objects differ byte for
/// byte; `/Brepro` derives that field from the image contents instead. ELF
/// and Mach-O carry no such field, which is why only the COFF path needs it.
#[cfg(any(windows, test))]
fn windows_reproducible_link_flags(reproducible: bool) -> &'static [&'static str] {
    if reproducible { &["/Brepro"] } else { &[] }
}

/// Compile-time path to the musl runtime archive, or `None` when
/// the rustup `x86_64-unknown-linux-musl` target wasn't installed
/// at cli build time. Populated by `gossamer-cli/build.rs`.
const MUSL_RUNTIME_LIB: Option<&str> = option_env!("GOSSAMER_RUNTIME_LIB_PATH_MUSL");

/// The `*-unknown-linux-musl` rustup triple for `arch`. Cross builds
/// select the target's musl CRT and bindings archive from this rather
/// than the host arch, so a static-musl link follows the produced
/// binary's architecture.
fn musl_triple_for_arch(arch: &str) -> &'static str {
    match arch {
        "aarch64" => "aarch64-unknown-linux-musl",
        _ => "x86_64-unknown-linux-musl",
    }
}

/// rustup's self-contained musl CRT/libc directory under `sysroot`,
/// for the given `musl_triple`.
fn musl_self_contained_dir(sysroot: &Path, musl_triple: &str) -> PathBuf {
    sysroot
        .join("lib")
        .join("rustlib")
        .join(musl_triple)
        .join("lib")
        .join("self-contained")
}

/// `true` when the rustup `x86_64-unknown-linux-musl` self-contained CRT
/// directory exists right now. `MUSL_RUNTIME_LIB` is baked at CLI build
/// time, but the rustup target can be removed afterward; this re-checks
/// at link time so a stale bake falls back to the gnu link rather than
/// failing the build. Warns once when it falls back, since the user asked
/// (via `--release`) for the static-musl link. The result is cached - the
/// musl state cannot change within a single `gos build`.
fn musl_runtime_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let crt_present = rustc_sysroot().is_ok_and(|sysroot| {
            musl_self_contained_dir(&sysroot, musl_triple_for_arch(std::env::consts::ARCH)).exists()
        });
        let runtime_present =
            find_runtime_lib_for_target(musl_triple_for_arch(std::env::consts::ARCH)).is_ok();
        crt_present && runtime_present
    })
}

/// Says, once, that a release link which would be static musl links against
/// the host libc instead. Only a link says it: deciding what a build would
/// produce, as `gos run` does before starting one, is silent.
fn warn_if_static_musl_unavailable(opts: LinkOptions) {
    if opts.release && !opts.dynamic && cfg!(target_os = "linux") && !musl_runtime_available() {
        eprintln!(
            "warning: the static-musl release link is unavailable \
             (the musl target or matching Gossamer runtime is not installed); \
             linking dynamically against the host libc instead. Run \
             `rustup target add {target}` and reinstall Gossamer to restore \
             self-contained release binaries.",
            target = musl_triple_for_arch(std::env::consts::ARCH),
        );
    }
}

/// Resolve where the linked binary should land. `--out-dir` wins
/// when supplied; otherwise the project-relative `target/` layout
/// rules. `target_is_windows` is the *produced binary's* OS (see
/// [`resolve_output_path`]), not necessarily the host's.
fn output_path(
    file: &Path,
    unit_name: &str,
    release: bool,
    out_dir: Option<&Path>,
    target_is_windows: bool,
) -> Result<PathBuf> {
    if let Some(dir) = out_dir {
        fs::create_dir_all(dir).map_err(|e| anyhow!("creating {}: {e}", dir.display()))?;
        return Ok(dir.join(platform_exe_name(unit_name, target_is_windows)));
    }
    resolve_output_path(file, unit_name, release, target_is_windows)
}

/// Resolves `--target`. `None` or the host triple takes the host
/// build path. A registered, Linux-target triple cross-builds
/// through the same `try_native_build` pipeline; the codegen target
/// override makes the `-mtriple` passed to opt/llc, the i128 ABI
/// marshalling, and the incremental object-cache key all follow the
/// requested triple.
fn cross_target(target: Option<&str>) -> Result<Option<&str>> {
    let host = gossamer_driver::TargetTriple::host();
    Ok(match target {
        Some(triple) if triple != host.as_str() => {
            // Reject unknown triples here so the error is a clean parse
            // failure, not a linker blow-up.
            gossamer_driver::LinkerOptions::for_target(triple)
                .ok_or_else(|| anyhow!("unknown target `{triple}`"))?;
            // The cross output is always a Linux ELF; producing a macOS
            // Mach-O or Windows PE from another host needs an external
            // SDK this toolchain does not bundle.
            if resolve_link_target(Some(triple)).os != Os::Linux {
                return Err(anyhow!(
                    "cross-compiling to `{triple}` is not supported; only \
                     `*-linux-*` targets can be cross-built (the produced \
                     binary is always Linux/ELF)"
                ));
            }
            gossamer_codegen_llvm::set_target_triple(triple.to_string());
            gossamer_resolve::set_cfg_target_triple(triple);
            Some(triple)
        }
        _ => None,
    })
}

fn run(file: &PathBuf, request: &BuildRequest<'_>) -> Result<()> {
    let Some(lock_path) = std::env::var_os(BACKGROUND_BUILD_LOCK).map(PathBuf::from) else {
        return build_entry(file, request);
    };
    // The lock is held for the whole build and released when the process
    // ends, however it ends; a build already holding it is producing the
    // same executable, so this one has nothing to add. A run that started
    // this build may have handed over the lock it took already.
    let lock = if std::env::var_os(BACKGROUND_BUILD_LOCK_HELD).is_some() {
        None
    } else {
        let Ok(lock) = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
        else {
            return build_entry(file, request);
        };
        if lock.try_lock().is_err() {
            return Ok(());
        }
        Some(lock)
    };
    // A build a run started works below the program it is for, and the
    // compiler tools it starts inherit that.
    gossamer_runtime::safe_priority::lower_own_priority();
    let result = build_entry(file, request);
    if result.is_err()
        && let Some(key) = std::env::var_os(BACKGROUND_BUILD_KEY)
    {
        let _ = fs::write(
            failed_build_record(&lock_path),
            key.to_string_lossy().as_bytes(),
        );
    }
    drop(lock);
    result
}

/// Set on a background build that already holds its lock, handed over by the
/// run that started it.
pub(crate) const BACKGROUND_BUILD_LOCK_HELD: &str = "GOS_RUN_BUILD_LOCK_HELD";

/// The key `gos run` computed for the inputs a background build is for,
/// which the build records when those inputs fail to build.
pub(crate) const BACKGROUND_BUILD_KEY: &str = "GOS_RUN_BUILD_KEY";

fn build_entry(file: &PathBuf, request: &BuildRequest<'_>) -> Result<()> {
    let target = request.target;
    let opts = request.link;
    let release = opts.release;
    let out_dir = request.out_dir.as_deref();
    let explain_profile = request.explain_profile;
    let started = Instant::now();
    let mut build_timings = BuildTimings::default();
    let cross_target = prepare_target(file, target, explain_profile, opts)?;

    if let Some(library) = library::target_for(file)? {
        return library::build(file, request, &library);
    }
    let unit_name = default_unit_name(file);
    // `cross_target` is `Some` only for a validated `*-linux-*` triple (see
    // above), so a cross build's produced binary is never Windows even when
    // the host compiling it is.
    let target_is_windows = cross_target.is_none() && cfg!(windows);
    let out_path = output_path(file, &unit_name, release, out_dir, target_is_windows)?;
    let phase_started = Instant::now();
    let unit = read_entry_unit(file)?;
    build_timings.bundle = phase_started.elapsed();
    let target = UnitTarget {
        name: &unit_name,
        out: &out_path,
        cross: cross_target,
    };
    compile_unit(file, request, unit, &target, started, build_timings)
}

/// Builds the test program `gos test --native` assembled from `file`'s unit
/// into the executable `out`, with the link options of a debug `gos run`.
pub(crate) fn build_test_program(file: &Path, unit: EntryUnit, out: &Path) -> Result<()> {
    let request = BuildRequest {
        path: None,
        bin: None,
        target: None,
        link: run_link_options(false, file),
        out_dir: None,
        timings: false,
        explain_profile: false,
        uniqueness_report: false,
        purpose: Purpose::Test,
    };
    let name = default_unit_name(file);
    let target = UnitTarget {
        name: &name,
        out,
        cross: None,
    };
    compile_unit(
        &file.to_path_buf(),
        &request,
        unit,
        &target,
        Instant::now(),
        BuildTimings::default(),
    )
}

/// What a unit builds into: its name, the executable, and the cross target.
struct UnitTarget<'a> {
    name: &'a str,
    out: &'a Path,
    cross: Option<&'a str>,
}

/// Checks and compiles the assembled `unit` of `file` into `target`, reusing
/// the executable a build of the same inputs left.
fn compile_unit(
    file: &PathBuf,
    request: &BuildRequest<'_>,
    unit: EntryUnit,
    target: &UnitTarget<'_>,
    started: Instant,
    mut build_timings: BuildTimings,
) -> Result<()> {
    let opts = request.link;
    let timings = request.timings;
    let unit_name = target.name;
    let out_path = target.out.to_path_buf();
    let cross_target = target.cross;
    let source = unit.source;
    let phase_started = Instant::now();
    let build_key = build_artifact_key(file, &source, cross_target, opts, &out_path)?;
    let stamp_path = build_stamp_path(file, &out_path);
    let unchanged = (!reports_on_compile(request))
        .then(|| load_unchanged_build(&stamp_path, &out_path, &build_key));
    if let Some(outcome) = unchanged.flatten() {
        build_timings.stamp = phase_started.elapsed();
        build_timings.total = started.elapsed();
        if request.purpose == Purpose::Build {
            report_artifact(&outcome, &out_path);
        }
        if timings {
            build_timings.print(true);
        }
        return Ok(());
    }
    build_timings.stamp = phase_started.elapsed();
    let _ = fs::remove_file(&stamp_path);

    let phase_started = Instant::now();
    let ValidatedSource {
        sf,
        resolutions,
        table,
        tcx,
        comptime_inputs,
        program_end,
    } = validate_source(
        file,
        source,
        &mut build_timings,
        (unit.entry.as_path(), unit.origins.as_slice()),
        request.purpose,
    )?;
    build_timings.frontend = phase_started.elapsed();
    profile_rss_stage("build_frontend_released");
    let library = !c_header::declares_main(&sf);
    let checked = gossamer_driver::CheckedFrontend {
        sf,
        resolutions,
        table,
        tcx,
    };
    if library {
        library::compile(unit_name, file, request, checked, &mut build_timings)?;
        if timings {
            build_timings.total = started.elapsed();
            build_timings.print(false);
        }
        return Ok(());
    }
    let paths = BuildPaths {
        unit_name,
        input: file,
        out: &out_path,
    };
    let outcome = try_native_build(
        &paths,
        opts,
        cross_target,
        checked,
        program_end,
        &mut build_timings,
    )
    .map_err(|err| anyhow!("build: {}", err.user_message()))?;
    let mut recorded_inputs = comptime_inputs;
    recorded_inputs.extend(outcome.native_inputs.iter().cloned());
    store_successful_build(
        &stamp_path,
        &out_path,
        &build_key,
        &outcome,
        &recorded_inputs,
    );
    if request.purpose == Purpose::Build {
        report_artifact(&outcome, &out_path);
    }
    if timings {
        build_timings.total = started.elapsed();
        build_timings.print(false);
    }
    Ok(())
}

/// Resolves the `--target` a build of `file` is for, after the notes and
/// plan a build prints before it starts.
fn prepare_target<'t>(
    file: &Path,
    target: Option<&'t str>,
    explain_profile: bool,
    opts: LinkOptions,
) -> Result<Option<&'t str>> {
    warn_if_pgo_profile_is_stale(file);
    let cross_target = cross_target(target)?;
    if explain_profile {
        print_profile_plan(cross_target, opts, file);
    }
    Ok(cross_target)
}

/// The executable a `gos build [--release] --out-dir out_dir` of `file` would
/// leave, with the key its inputs hash to today; `current` says the
/// executable on disk was built from exactly those inputs.
pub(crate) struct RunArtifact {
    pub(crate) path: PathBuf,
    pub(crate) key: String,
    pub(crate) current: bool,
}

/// What a build of `file`, bundled as `source`, into `out_dir` stands at,
/// without building. `None` for a library.
pub(crate) fn run_artifact(
    file: &Path,
    source: &str,
    out_dir: &Path,
    release: bool,
) -> Result<Option<RunArtifact>> {
    if library::target_for(file)?.is_some() {
        return Ok(None);
    }
    let opts = run_link_options(release, file);
    let path = out_dir.join(platform_exe_name(&default_unit_name(file), cfg!(windows)));
    let key = build_artifact_key(file, source, None, opts, &path)?;
    let current = load_unchanged_build(&build_stamp_path(file, &path), &path, &key).is_some();
    Ok(Some(RunArtifact { path, key, current }))
}

/// The link options of a build of `file` that `gos run` starts.
fn run_link_options(release: bool, file: &Path) -> LinkOptions {
    LinkOptions {
        release,
        debug_info: false,
        runtime: RuntimeBuild::Shipped,
        dynamic: false,
        windows_subsystem: windows_subsystem(file),
        report: ArtifactReport::Summary,
    }
}

/// Set on a build `gos run` starts in the background: the lock it holds while
/// it builds, so a second run does not start the same build again.
pub(crate) const BACKGROUND_BUILD_LOCK: &str = "GOS_RUN_BUILD_LOCK";

/// The file a background build that failed records its key in, beside its
/// lock, so runs do not retry inputs that cannot build until they change.
pub(crate) fn failed_build_record(lock: &Path) -> PathBuf {
    lock.with_file_name("failed-key")
}

/// Whether this build reports on or dumps its compile, which a current build
/// cannot stand in for.
fn reports_on_compile(request: &BuildRequest<'_>) -> bool {
    request.uniqueness_report
        || request.link.report == ArtifactReport::Sizes
        || gossamer_mir::remarks::any_enabled()
        || COMPILE_DUMP_VARS
            .iter()
            .any(|name| std::env::var_os(name).is_some())
}

/// The one line a finished build prints, whether it linked or found
/// the artifact still current.
fn report_artifact(outcome: &NativeBuildOutcome, out_path: &Path) {
    outln!(
        "build: {bytes}B native executable at {path} ({note})",
        bytes = outcome.size,
        path = out_path.display(),
        note = outcome.note,
    );
}

/// Emits a stable, machine-readable summary of the selected optimization
/// policy. This is deliberately available before the artifact-cache return so
/// a reporter can prove profile selection even when no codegen reruns.
fn print_profile_plan(cross_target: Option<&str>, opts: LinkOptions, input: &Path) {
    let planned_target = resolve_link_target(cross_target);
    let target = &planned_target;
    let static_musl = target.env == Env::Musl
        || (!target.is_cross && opts.want_static_musl() && !links_rust_bindings(input));
    let profile = if opts.release { "release" } else { "debug" };
    let (mir, llvm) = if opts.release {
        ("release-inline+optimise", "O3")
    } else {
        ("debug-checked", "O1")
    };
    let linker = match target.os {
        Os::MacOs => {
            if opts.release {
                "macos:O1+dead-strip"
            } else {
                "macos:O0"
            }
        }
        Os::Windows => {
            if opts.release {
                "windows:OPT-REF+ICF"
            } else {
                "windows:NOREF+NOICF"
            }
        }
        Os::Linux if static_musl => "linux:static-musl",
        Os::Linux => "linux:dynamic",
        os => os.name(),
    };
    let triple = linked_triple(&target.triple, static_musl);
    let loop_idiom_disabled =
        opts.release && gossamer_codegen_llvm::loop_idiom_disabled(static_musl, &triple);
    eprintln!(
        "build-profile: {{\"profile\":\"{profile}\",\"target\":\"{triple}\",\"mir\":\"{mir}\",\"llvm\":\"{llvm}\",\"static_musl\":{static_musl},\"loop_idiom_disabled\":{loop_idiom_disabled},\"link\":\"{linker}\",\"runtime_profile\":\"embedded\"}}",
    );
}

/// The triple a binary is linked for: a GNU triple built as a static-musl
/// artifact links against musl.
fn linked_triple(triple: &str, static_musl: bool) -> String {
    match triple.strip_suffix("-linux-gnu") {
        Some(arch_vendor) if static_musl => format!("{arch_vendor}-linux-musl"),
        _ => triple.to_string(),
    }
}

/// Wall-clock accounting for the native build critical path. The values are
/// deliberately emitted by the CLI rather than the driver so library callers
/// do not inherit a reporting policy.
#[derive(Default)]
struct BuildTimings {
    bundle: Duration,
    stamp: Duration,
    autoderive: Duration,
    comptime: Duration,
    frontend: Duration,
    parse: Duration,
    resolve: Duration,
    typecheck: Duration,
    exhaustiveness: Duration,
    arena_escape: Duration,
    parse_cache_hit: bool,
    body_count: usize,
    pruned_count: usize,
    llvm_object_count: usize,
    cranelift_companion: bool,
    mir: gossamer_driver::MirPhaseTimes,
    codegen: Duration,
    link: Duration,
    total: Duration,
}

/// Where a build's codegen time went, read from the LLVM backend.
fn codegen_phases() -> gossamer_codegen_llvm::CodegenPhaseTimes {
    gossamer_codegen_llvm::codegen_phase_times()
}

impl BuildTimings {
    fn print(&self, cache_hit: bool) {
        let phases = codegen_phases();
        outln!(
            "build-timings: {{\"bundle_us\":{},\"stamp_us\":{},\"autoderive_us\":{},\"comptime_us\":{},\"frontend_us\":{},\"parse_us\":{},\"resolve_us\":{},\"typecheck_us\":{},\"exhaustiveness_us\":{},\"arena_escape_us\":{},\"parse_cache_hit\":{},\"body_count\":{},\"pruned_count\":{},\"llvm_object_count\":{},\"cranelift_companion\":{},\"hir_us\":{},\"mir_lower_us\":{},\"specialise_us\":{},\"mir_passes_us\":{},\"mir_verify_us\":{},\"codegen_us\":{},\"cachekey_us\":{},\"render_us\":{},\"llvm_tool_us\":{},\"link_us\":{},\"total_us\":{},\"final_artifact_cache_hit\":{cache_hit}}}",
            self.bundle.as_micros(),
            self.stamp.as_micros(),
            self.autoderive.as_micros(),
            self.comptime.as_micros(),
            self.frontend.as_micros(),
            self.parse.as_micros(),
            self.resolve.as_micros(),
            self.typecheck.as_micros(),
            self.exhaustiveness.as_micros(),
            self.arena_escape.as_micros(),
            self.parse_cache_hit,
            self.body_count,
            self.pruned_count,
            self.llvm_object_count,
            self.cranelift_companion,
            self.mir.hir.as_micros(),
            self.mir.mir_lower.as_micros(),
            self.mir.specialise.as_micros(),
            self.mir.passes.as_micros(),
            self.mir.verify.as_micros(),
            self.codegen.as_micros(),
            phases.cache_key_us,
            phases.render_us,
            phases.tool_us,
            self.link.as_micros(),
            self.total.as_micros(),
        );
    }
}

/// Stamp format identity. A stamp written by an older toolchain is
/// read as a miss, so a format that gained a field never reads one
/// that could not carry it as though it did.
const BUILD_STAMP_VERSION: &str = "gossamer-linked-artifact-v2";

/// Variables that ask a compile to write its intermediate forms out.
const COMPILE_DUMP_VARS: [&str; 3] = ["GOS_LLVM_DUMP", "GOS_LLVM_DUMP_MIR", "GOS_DUMP_MIR_RC"];

/// Variables that ask a compile to trace what it does as it goes.
const COMPILE_TRACE_VARS: [&str; 4] = [
    "GOS_DUMP_MIR",
    "GOS_LLVM_TRACE",
    "GOS_LINK_VERBOSE",
    "GOS_PIPELINE_TRACE",
];

/// Whether the environment asks a compile to dump, trace, or remark on what
/// it does: output its reader wants to see, and which only a compile that
/// actually runs produces.
pub(crate) fn compile_reports_requested() -> bool {
    gossamer_mir::remarks::any_enabled()
        || COMPILE_DUMP_VARS
            .iter()
            .chain(&COMPILE_TRACE_VARS)
            .any(|name| std::env::var_os(name).is_some())
}

/// Hashes the environment that changes what a build produces: LLVM selection
/// and tuning, link-driver changes, PGO, deployment targeting, and externally
/// supplied runtime, bindings and link order, with the identity of each file
/// such a variable names.
fn add_build_environment(add: &mut impl FnMut(&str, &[u8])) {
    for name in [
        "AR",
        "CC",
        "CFLAGS",
        "GOS_CC",
        "GOS_BUILD_CACHE",
        "GOS_LLC",
        "GOS_LLVM_CLANG",
        "GOS_LLVM_JOBS",
        "GOS_LLVM_MCPU",
        "GOS_LLVM_OPT",
        "GOS_LLVM_SPLIT_TOOLS",
        "GOS_LLVM_UNWIND",
        "GOS_PGO_COLLECT",
        "GOS_PGO_PROFILE",
        "GOS_RUNTIME_LIB",
        "GOS_SYMBOL_ORDER",
        "MACOSX_DEPLOYMENT_TARGET",
        "RUSTFLAGS",
        "RUSTUP_TOOLCHAIN",
    ] {
        if let Some(value) = std::env::var_os(name) {
            add(name, value.to_string_lossy().as_bytes());
            if matches!(
                name,
                "GOS_PGO_PROFILE" | "GOS_RUNTIME_LIB" | "GOS_SYMBOL_ORDER"
            ) {
                add(
                    "env-file",
                    file_stamp_identity(Path::new(&value)).as_bytes(),
                );
            }
        }
    }
    // `GOS_RUNTIME_LIB_<TRIPLE>` names the archive one target links.
    let mut archives: Vec<_> = std::env::vars_os()
        .filter(|(name, _)| name.to_string_lossy().starts_with("GOS_RUNTIME_LIB_"))
        .collect();
    archives.sort();
    for (name, path) in archives {
        add("env-archive", name.to_string_lossy().as_bytes());
        add("env-file", file_stamp_identity(Path::new(&path)).as_bytes());
    }
}

/// Fingerprints everything available before the frontend that can affect the
/// linked artifact. The bundled source covers sibling modules, while project
/// metadata, tool/runtime identity, target flags, PGO inputs, and linker
/// environment prevent a successful artifact from surviving a relevant
/// configuration change.
fn build_artifact_key(
    file: &Path,
    source: &str,
    target: Option<&str>,
    opts: LinkOptions,
    out_path: &Path,
) -> Result<String> {
    // The object code and final linker invocation differ between static musl
    // and dynamic links. Include the resolved policy, not just the user flag:
    // installing or removing the musl target between builds must invalidate a
    // cached dynamic/static artifact rather than reusing the wrong binary.
    let resolved_target = resolve_link_target(target);
    let static_musl = resolved_target.env == Env::Musl
        || (!resolved_target.is_cross && opts.want_static_musl() && !links_rust_bindings(file));
    let mut hash = gossamer_pkg::sha256::Hasher::new();
    let mut add = |label: &str, bytes: &[u8]| {
        hash.update(label.as_bytes());
        hash.update(&[0]);
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    add("version", BUILD_STAMP_VERSION.as_bytes());
    // The target and the features each package builds with.
    add("cfg", gossamer_resolve::cfg_target_key().as_bytes());
    add("source", source.as_bytes());
    add("entry", file.to_string_lossy().as_bytes());
    add("output", out_path.to_string_lossy().as_bytes());
    add(
        "options",
        format!(
            "target={}|release={}|debug={}|frame_pointers={}|dynamic={}|static_musl={static_musl}|reproducible={}|subsystem={:?}",
            target.unwrap_or("host"),
            opts.release,
            opts.debug_info,
            wants_frame_pointers(file, opts),
            opts.dynamic,
            gossamer_codegen_llvm::reproducible_enabled(),
            opts.windows_subsystem,
        )
        .as_bytes(),
    );
    if let Ok(exe) = std::env::current_exe() {
        add("compiler", file_stamp_identity(&exe).as_bytes());
    }
    for name in ["project.toml", "gos.lock"] {
        if let Some(path) = find_ancestor_file(file, name)
            && let Ok(contents) = fs::read(&path)
        {
            add(name, &contents);
        }
    }
    // The executable links the bindings' Rust code, so an edit to any of
    // their sources, or a change to what Cargo builds them with, is a
    // different build. The files beyond the bindings' own trees that the
    // archive was built from are recorded inputs of the stamp instead.
    let context = crate::paths::project_context_for_entry(file);
    if let Some(Ok(manifest)) = context.binding_manifest()
        && !manifest.rust_bindings.is_empty()
    {
        let dir = context.manifest_dir().unwrap_or_else(|| PathBuf::from("."));
        let fingerprint = gossamer_driver::binding_library::bindings_source_fingerprint(
            &manifest.rust_bindings,
            &dir,
        )
        .with_context(|| format!("reading the Rust bindings of {}", dir.display()))?;
        add("rust-bindings", fingerprint.as_bytes());
        let identity =
            gossamer_driver::binding_build::static_bindings_build_identity(&manifest, &dir)
                .context("locating the Rust bindings cache")?;
        add("rust-bindings-build", identity.as_bytes());
    }
    for path in [
        option_env!("GOSSAMER_RUNTIME_LIB_PATH").map(PathBuf::from),
        MUSL_RUNTIME_LIB.map(PathBuf::from),
        std::env::var_os("GOS_RUNTIME_LIB").map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    {
        add("runtime", file_stamp_identity(&path).as_bytes());
    }
    add_build_environment(&mut add);
    match gossamer_codegen_llvm::pgo_mode() {
        Some(gossamer_codegen_llvm::PgoMode::Collect(path)) => {
            add("pgo-collect", path.to_string_lossy().as_bytes());
        }
        Some(gossamer_codegen_llvm::PgoMode::Profile(path)) => {
            add("pgo-profile", file_stamp_identity(&path).as_bytes());
        }
        None => {}
    }
    Ok(hash.finalize_hex())
}

fn find_ancestor_file(entry: &Path, name: &str) -> Option<PathBuf> {
    entry
        .parent()?
        .ancestors()
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

fn file_stamp_identity(path: &Path) -> String {
    let mut text = path.to_string_lossy().into_owned();
    if let Ok(meta) = fs::metadata(path) {
        text.push_str(&format!("|len={}", meta.len()));
        if let Ok(modified) = meta.modified()
            && let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH)
        {
            text.push_str(&format!("|mtime={}", since_epoch.as_nanos()));
        }
    }
    text
}

fn build_stamp_path(entry: &Path, out_path: &Path) -> PathBuf {
    let root = find_ancestor_file(entry, "project.toml")
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .or_else(|| out_path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let output_key = gossamer_pkg::sha256::hex(out_path.to_string_lossy().as_bytes());
    root.join(".gos-cache")
        .join("link-stamps")
        .join(format!("{output_key}.stamp"))
}

fn load_unchanged_build(
    stamp_path: &Path,
    out_path: &Path,
    expected_key: &str,
) -> Option<NativeBuildOutcome> {
    let stamp = fs::read_to_string(stamp_path).ok()?;
    let mut lines = stamp.lines();
    if lines.next()? != BUILD_STAMP_VERSION || lines.next()? != expected_key {
        return None;
    }
    let expected_output_identity = lines.next()?;
    if file_stamp_identity(out_path) != expected_output_identity {
        return None;
    }
    let note = lines.next()?.to_string();
    // The comptime inputs are the half of the input set the key cannot
    // carry: which files a `comptime` region reads is decided by
    // running it, which happens after the key is formed. Each one is
    // re-stated here and compared with what it says today, so an edited
    // embedded asset is a miss exactly as an edited source is.
    let recorded: Vec<String> = lines.map(str::to_string).collect();
    crate::unit_cache::inputs_unchanged(&recorded)?;
    let size = fs::metadata(out_path).ok()?.len();
    Some(NativeBuildOutcome {
        native_inputs: Vec::new(),
        size,
        note: format!("{note}, unchanged"),
    })
}

fn store_successful_build(
    stamp_path: &Path,
    out_path: &Path,
    key: &str,
    outcome: &NativeBuildOutcome,
    comptime_inputs: &[PathBuf],
) {
    let Some(parent) = stamp_path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let mut contents = format!(
        "{BUILD_STAMP_VERSION}\n{key}\n{}\n{}\n",
        file_stamp_identity(out_path),
        outcome.note,
    );
    for path in comptime_inputs {
        let Some(line) = crate::unit_cache::comptime_input_line(path) else {
            // Nothing recorded means nothing to compare, and a stamp
            // that cannot state its whole input set must not be one a
            // later build trusts.
            return;
        };
        contents.push_str(&line);
        contents.push('\n');
    }
    let tmp = stamp_path.with_extension(format!("tmp-{}", std::process::id()));
    if fs::write(&tmp, contents).is_ok() {
        let _ = fs::rename(&tmp, stamp_path);
    }
}

/// Parses, resolves, and typechecks `source`. Renders diagnostics
/// to stderr on failure and returns a hard error so the caller
/// stops before reaching codegen. On success drops the
/// `SourceMap` and diagnostic vectors before returning so peak
/// RSS during backend lowering reflects only the live frontend
/// artifacts.
fn validate_source(
    file: &Path,
    source: String,
    timings: &mut BuildTimings,
    origins: (&Path, &[gossamer_pkg::bundle::BundledSpan]),
    purpose: Purpose,
) -> Result<ValidatedSource> {
    // Autoderive generates from_json/to_json (and friends), and the comptime
    // fold evaluates `comptime` regions and splices in their result literals
    // so the native backend compiles a constant. What the fold read is as
    // much an input of this build as the source is: the same text over
    // different bytes is a different program, and the stamp has to be able
    // to tell.
    let prepared = crate::unit_cache::prepare(&source, &file.to_string_lossy(), origins.1);
    // The prepared text supersedes the file contents for every subsequent
    // frontend stage. Release the original before parsing so large generated
    // files do not overlap the resolver, type table, and backend artifacts.
    drop(source);
    timings.autoderive = prepared.autoderive;
    timings.comptime = prepared.comptime;
    if let Some(err) = prepared.fold_error {
        return Err(err);
    }
    let generated_len = prepared.generated_len;
    let unit_origins = prepared.origins;
    let comptime_inputs = prepared.comptime_inputs;
    let program = prepared.program;
    let augmented = prepared.source;
    let program_end = gossamer_parse::autoderive::program_source_end(&augmented);
    let mut map = gossamer_lex::SourceMap::new();
    let file_id = map.add_file(file.to_string_lossy().into_owned(), augmented);
    crate::paths::register_unit_origins(&mut map, file_id, origins.0, &unit_origins);
    crate::paths::register_generated_tail(&mut map, file_id, generated_len);
    let render_opts = gossamer_diagnostics::RenderOptions {
        colour: crate::paths::stderr_supports_colour(),
    };
    // `build` runs the same authoritative front-end gate as `check` /
    // `run` - including exhaustiveness (a non-exhaustive `match` would
    // otherwise compile to a binary that segfaults on the unmatched arm)
    // and the canonical-`std`-path check (GR0005). Anything the gate
    // rejects must never reach codegen.
    let outcome =
        gossamer_driver::check_frontend_with_program(map.source(file_id), file_id, program);
    timings.parse = outcome.timings.parse;
    timings.resolve = outcome.timings.resolve;
    timings.typecheck = outcome.timings.typecheck;
    timings.exhaustiveness = outcome.timings.exhaustiveness;
    timings.arena_escape = outcome.timings.arena_escape;
    timings.parse_cache_hit = outcome.timings.parse_cache_hit;
    for diag in &outcome.warnings {
        eprintln!("{}", gossamer_diagnostics::render(diag, &map, render_opts));
    }
    if let Some(path) = std::env::var_os(RUN_WARNINGS) {
        let mut text = String::new();
        for diag in &outcome.warnings {
            text.push_str(&gossamer_diagnostics::render(diag, &map, render_opts));
            text.push('\n');
        }
        let _ = std::fs::write(path, text);
    }
    if !outcome.diagnostics.is_empty() {
        for diag in &outcome.diagnostics {
            eprintln!("{}", gossamer_diagnostics::render(diag, &map, render_opts));
        }
        return Err(anyhow!(
            "{} front-end error(s); {}",
            outcome.diagnostics.len(),
            purpose.refusal()
        ));
    }
    profile_rss_stage("build_frontend_checked");
    // The backend resolves a MIR span to the line a panic report names, and
    // the source map does not outlive the frontend, so hand over the compact
    // line table first.
    gossamer_driver::register_source_positions(
        &gossamer_lex::report_path(&file.to_string_lossy()),
        &map,
        file_id,
    );
    // Drop the source map before backend lowering so peak RSS reflects
    // only the live frontend artifacts.
    drop(map);
    let gossamer_driver::CheckedFrontend {
        sf,
        resolutions,
        table,
        tcx,
    } = outcome.checked;
    Ok(ValidatedSource {
        sf,
        resolutions,
        table,
        tcx,
        comptime_inputs,
        program_end,
    })
}

/// A validated front end, plus the paths its comptime fold read.
struct ValidatedSource {
    sf: gossamer_ast::SourceFile,
    resolutions: gossamer_resolve::Resolutions,
    table: gossamer_types::TypeTable,
    tcx: gossamer_types::TyCtxt,
    /// Files a `comptime` region read while folding this source. They
    /// belong to the build's input set even though nothing in the
    /// source names them.
    comptime_inputs: Vec<PathBuf>,
    /// Where the program's own text ends in the checked source.
    program_end: usize,
}

struct NativeBuildOutcome {
    size: u64,
    note: String,
    /// The `[native]` sources and headers the build compiled, which the
    /// up-to-date stamp records beside the comptime inputs.
    native_inputs: Vec<PathBuf>,
}

/// Why the native-build path bailed. Each variant carries a pre-
/// formatted one-line reason suitable for user output.
pub(crate) enum NativeBuildError {
    /// MIR-to-native codegen failed after frontend validation succeeded.
    BackendFailed(String),
    /// Host `cc` ran but returned non-zero.
    LinkerFailed(String),
    /// Host `cc` (or `$CC`) was not executable.
    LinkerMissing(String),
    /// Filesystem error writing the object file or output binary.
    Io(anyhow::Error),
}

impl NativeBuildError {
    pub(crate) fn user_message(&self) -> String {
        match self {
            Self::BackendFailed(reason) => format!("native backend failed: {reason}"),
            Self::LinkerFailed(reason) => format!("linker failed: {reason}"),
            Self::LinkerMissing(reason) => format!("linker unavailable: {reason}"),
            Self::Io(err) => format!("filesystem error during build: {err:#}"),
        }
    }
}

/// Locates `libgossamer_runtime.a` - the static library produced
/// by the `gossamer-runtime` crate with `crate-type =
/// ["staticlib", "rlib"]`. Tries `$GOS_RUNTIME_LIB`, then the
/// install layout around the executable, then `target/<profile>/`
/// under the current directory, and only then the path baked in at
/// cli build time.
///
/// The bake comes last because it names the tree the cli itself was
/// compiled in: an installed toolchain must resolve its runtime from
/// its own prefix, and a path inside someone's checkout is a
/// last-resort fallback for a binary moved out of its build
/// directory.
///
/// Public to the crate so `cmd::env` can surface the resolved
/// path in `gos env`.
pub(crate) fn find_runtime_lib() -> std::result::Result<PathBuf, NativeBuildError> {
    if let Ok(env) = std::env::var("GOS_RUNTIME_LIB") {
        let p = PathBuf::from(env);
        if p.exists() {
            return Ok(p);
        }
    }
    let lib_names: &[&str] = if cfg!(target_env = "msvc") {
        &["gossamer_runtime.lib", "libgossamer_runtime.a"]
    } else {
        &["libgossamer_runtime.a", "gossamer_runtime.lib"]
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut push_with_names = |dir: &Path| {
        for name in lib_names {
            candidates.push(dir.join(name));
        }
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            push_with_names(parent);
            if let Some(grandparent) = parent.parent() {
                push_with_names(grandparent);
                push_with_names(&grandparent.join("lib"));
            }
        }
    }
    push_with_names(Path::new("target/release"));
    push_with_names(Path::new("target/debug"));
    if let Some(baked) = option_env!("GOSSAMER_RUNTIME_LIB_PATH") {
        candidates.push(PathBuf::from(baked));
    }
    for c in &candidates {
        if c.exists() {
            return Ok(c.clone());
        }
    }
    Err(NativeBuildError::LinkerMissing(format!(
        "runtime static lib not found (tried both libgossamer_runtime.a \
         and gossamer_runtime.lib); set GOS_RUNTIME_LIB or run \
         `cargo build --release --package gossamer-runtime`. tried: {candidates:?}"
    )))
}

/// Resolved link context for a build: the target triple decomposed
/// into the OS / arch / env that drive linker and runtime-archive
/// selection, plus whether this is a cross build (target != host).
struct LinkTarget {
    triple: String,
    os: Os,
    arch: &'static str,
    env: Env,
    is_cross: bool,
}

/// The host build machine's OS family.
fn host_os() -> Os {
    Os::host()
}

/// Resolves the link context for `target` (the host triple when
/// `None`). The OS / arch / env are parsed from the triple text so they
/// describe the produced binary, not the host.
fn resolve_link_target(target: Option<&str>) -> LinkTarget {
    let host = gossamer_driver::TargetTriple::host().as_str().to_string();
    let triple = target.map_or_else(|| host.clone(), str::to_string);
    let is_cross = triple != host;
    let parsed = Target::parse(&triple);
    let arch = match parsed.arch() {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "riscv64" => "riscv64",
        _ => "unknown",
    };
    LinkTarget {
        os: parsed.os(),
        env: parsed.env(),
        triple,
        arch,
        is_cross,
    }
}

/// Resolves the runtime archive built *for* `triple`, in priority
/// order, never falling back to the host archive: a cross link must
/// not pull host-arch objects into a foreign-arch binary.
///
/// 1. `GOS_RUNTIME_LIB_<TRIPLE>` env override (path must exist).
/// 2. `<gos-bin>/../lib/libgossamer_runtime-musl.a` for the installed
///    host-architecture musl runtime.
/// 3. `<gos-bin>/../lib/<triple>/libgossamer_runtime.a` (installed
///    cross-toolchain layout).
/// 4. The musl archive baked in at cli build time, only when `triple`
///    is the host arch's musl triple (the host == target musl case).
///    It names the tree the cli was compiled in, so it ranks below
///    every path an installed toolchain owns and above any other tree.
/// 5. `target/<triple>/{release,debug}/libgossamer_runtime.a` under the
///    working directory, for a cross target no other step names.
fn find_runtime_lib_for_target(triple: &str) -> std::result::Result<PathBuf, NativeBuildError> {
    runtime_lib_for_target(
        triple,
        std::env::current_exe().ok().as_deref(),
        MUSL_RUNTIME_LIB,
        Path::new("."),
    )
}

/// [`find_runtime_lib_for_target`] for the cli at `exe`, built with the musl
/// archive `baked`, looking under `cwd` last.
fn runtime_lib_for_target(
    triple: &str,
    exe: Option<&Path>,
    baked: Option<&str>,
    cwd: &Path,
) -> std::result::Result<PathBuf, NativeBuildError> {
    let env_key = format!(
        "GOS_RUNTIME_LIB_{}",
        triple.replace(['-', '.'], "_").to_uppercase()
    );
    if let Ok(p) = std::env::var(&env_key) {
        let p = PathBuf::from(p);
        if p.exists() {
            return Ok(p);
        }
    }
    if triple == musl_triple_for_arch(std::env::consts::ARCH)
        && let Some(exe) = exe
        && let Some(libdir) = exe.parent().and_then(Path::parent).map(|gp| gp.join("lib"))
    {
        let cand = libdir.join("libgossamer_runtime-musl.a");
        if cand.exists() {
            return Ok(cand);
        }
    }
    if let Some(exe) = exe
        && let Some(libdir) = exe
            .parent()
            .and_then(Path::parent)
            .map(|gp| gp.join("lib").join(triple))
    {
        let cand = libdir.join("libgossamer_runtime.a");
        if cand.exists() {
            return Ok(cand);
        }
    }
    if let Some(baked) = baked
        && triple == musl_triple_for_arch(std::env::consts::ARCH)
    {
        let p = PathBuf::from(baked);
        if p.exists() {
            return Ok(p);
        }
    }
    for profile in ["release", "debug"] {
        let cand = cwd
            .join("target")
            .join(triple)
            .join(profile)
            .join("libgossamer_runtime.a");
        if cand.exists() {
            return Ok(cand);
        }
    }
    Err(NativeBuildError::LinkerMissing(format!(
        "no runtime archive for target `{triple}`. Build it with \
         `cargo build --release --target {triple} -p gossamer-runtime`, \
         or set {env_key}."
    )))
}

/// The conventional GNU cross compiler driver for a same-OS Linux
/// cross. Honours the cargo `CARGO_TARGET_<TRIPLE>_LINKER` convention,
/// then `GOS_CROSS_CC`, then the Debian `<arch>-linux-gnu-gcc` package
/// spelling derived from the target arch.
fn cross_cc(lt: &LinkTarget) -> String {
    let key = format!(
        "CARGO_TARGET_{}_LINKER",
        lt.triple.replace(['-', '.'], "_").to_uppercase()
    );
    std::env::var(&key)
        .or_else(|_| std::env::var("GOS_CROSS_CC"))
        .unwrap_or_else(|_| format!("{}-linux-gnu-gcc", lt.arch))
}

/// An ELF/GNU-flavor lld linker for the *host* triple, alongside any
/// leading flavor-selection arguments the caller must pass before its own
/// flags. Used for OS-crossing ELF links, where the host `cc` / `ld`
/// cannot emit the target's object format.
///
/// Prefers rustup's pre-named `gcc-ld/ld.lld[.exe]` wrapper (present on
/// every host this was verified against - Linux, macOS). Some hosts
/// (observed: Windows) ship the underlying `rust-lld[.exe]` binary
/// directly under `bin/` without that pre-named per-flavor copy; the
/// universal lld driver supports selecting the same GNU/ELF behavior
/// explicitly via a leading `-flavor gnu` argument, so falling back to
/// the bare binary is equivalent, not a workaround - it's the exact
/// pattern `link_windows_msvc` already uses successfully with `-flavor
/// link` to drive the same binary as the MSVC-flavor linker.
fn locate_host_lld() -> std::result::Result<(PathBuf, &'static [&'static str]), NativeBuildError> {
    let sysroot = rustc_sysroot()?;
    let host = gossamer_driver::TargetTriple::host();
    let bin_dir = sysroot
        .join("lib")
        .join("rustlib")
        .join(host.as_str())
        .join("bin");
    for name in ["ld.lld", "ld.lld.exe"] {
        let candidate = bin_dir.join("gcc-ld").join(name);
        if candidate.exists() {
            return Ok((candidate, &[]));
        }
    }
    for name in ["rust-lld", "rust-lld.exe"] {
        let candidate = bin_dir.join(name);
        if candidate.exists() {
            return Ok((candidate, &["-flavor", "gnu"]));
        }
    }
    Err(NativeBuildError::LinkerMissing(format!(
        "no ELF-capable lld found under {} \
         (looked for gcc-ld/ld.lld[.exe] and rust-lld[.exe]; needed for OS-crossing ELF links)",
        bin_dir.display(),
    )))
}

/// Creates the directory `out_path` is written into.
///
/// Every linker writes its temporaries beside the output before it writes the
/// output itself - mold's `.mold-XXXXXX` is the one that names the directory in
/// its error - so the directory has to exist ahead of the link rather than be
/// implied by `-o`. A manifest `output = "target/debug/app"` names one that no
/// earlier phase creates, which `--out-dir` does create for the paths carrying
/// it.
fn ensure_output_dir(out_path: &Path) -> std::result::Result<(), NativeBuildError> {
    let Some(parent) = out_path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(parent).map_err(|e| {
        NativeBuildError::Io(anyhow!(
            "creating output directory {}: {e}",
            parent.display()
        ))
    })
}

/// What a link combines into the executable.
struct LinkInputs<'a> {
    objects: &'a [PathBuf],
    runtime_lib: &'a Path,
    extra_archives: &'a [PathBuf],
    libraries: &'a NativeLinks,
}

/// Links the executable at `out_path`: written beside it under a name of its
/// own, then moved into place.
fn link_executable(
    lt: &LinkTarget,
    inputs: &LinkInputs<'_>,
    out_path: &Path,
    opts: LinkOptions,
    static_musl: bool,
) -> std::result::Result<(), NativeBuildError> {
    let LinkInputs {
        objects,
        runtime_lib,
        extra_archives,
        libraries,
    } = *inputs;
    let staged = staged_output_path(out_path);
    let staging = staged.parent().unwrap_or(out_path).to_path_buf();
    fs::create_dir_all(&staging)
        .map_err(|err| NativeBuildError::Io(anyhow!("creating {}: {err}", staging.display())))?;
    let linked = if !lt.is_cross && cfg!(all(windows, target_env = "msvc")) {
        let order = symbol_order(lt, &staged).map_err(NativeBuildError::Io)?;
        link_windows_msvc(
            objects,
            runtime_lib,
            extra_archives,
            libraries,
            &staged,
            order.as_deref(),
            opts,
        )
    } else if static_musl {
        link_posix_static_musl(
            lt,
            objects,
            runtime_lib,
            extra_archives,
            libraries,
            &staged,
            opts,
        )
    } else {
        link_posix(
            lt,
            objects,
            runtime_lib,
            extra_archives,
            libraries,
            &staged,
            opts,
        )
    }
    .and_then(|()| finish_executable(lt, objects, &staged, out_path, opts))
    .and_then(|()| publish_artifact(&staged, out_path));
    let _ = fs::remove_dir_all(&staging);
    linked
}

/// Trims the symbol table of the linked executable at `staged` to what reports
/// print, unless `-g` keeps it, and prints the `--size-report` of it, which
/// reads the full table first.
fn finish_executable(
    lt: &LinkTarget,
    objects: &[PathBuf],
    staged: &Path,
    out_path: &Path,
    opts: LinkOptions,
) -> std::result::Result<(), NativeBuildError> {
    let trims_elf = opts.want_strip() && lt.os.is_elf_unix();
    let sizes = opts.report == ArtifactReport::Sizes;
    let owners = if sizes || trims_elf {
        let program = symbols::program_symbols(objects).map_err(NativeBuildError::Io)?;
        let owners = if sizes {
            let data = fs::read(staged).map_err(|err| {
                NativeBuildError::Io(anyhow!("reading {}: {err}", staged.display()))
            })?;
            size_report::bytes_by_owner(&data, &program)
        } else {
            Vec::new()
        };
        if trims_elf {
            symbols::keep_report_symbols(staged, &program).map_err(NativeBuildError::Io)?;
        }
        owners
    } else {
        Vec::new()
    };
    if opts.want_strip() && lt.os == Os::MacOs {
        // Local symbols go; the global ones reports name frames by stay.
        let _ = std::process::Command::new("strip")
            .arg("-x")
            .arg(staged)
            .status();
    }
    if sizes {
        let data = fs::read(staged)
            .map_err(|err| NativeBuildError::Io(anyhow!("reading {}: {err}", staged.display())))?;
        out!("{}", size_report::render(out_path, &data, &owners));
    }
    Ok(())
}

/// Where a link writes the executable before it takes `out_path`'s place:
/// a directory of this process's own beside `out_path`, under `out_path`'s
/// own name. The rename that publishes it stays on one filesystem, two builds
/// of one output never write the same file, and the file keeps the name a
/// linker may record in it (an Apple ad-hoc signature's identifier).
fn staged_output_path(out_path: &Path) -> PathBuf {
    let name = out_path
        .file_name()
        .map_or_else(|| "out".into(), |name| name.to_string_lossy().into_owned());
    out_path
        .with_file_name(format!(".{name}.{}.partial", std::process::id()))
        .join(name)
}

/// Moves a linked executable into place in one step: a program already
/// running from `out_path` keeps its old file, and anything starting it sees
/// either the old executable or the new one, never a partial one.
fn publish_artifact(staged: &Path, out_path: &Path) -> std::result::Result<(), NativeBuildError> {
    let published = fs::rename(staged, out_path).or_else(|err| {
        // Windows refuses to replace an executable that is running, but lets
        // it be renamed, so the running one steps aside first.
        if cfg!(windows) && out_path.exists() {
            let aside = staged.with_extension("previous");
            fs::rename(out_path, &aside).and_then(|()| {
                let moved = fs::rename(staged, out_path);
                let _ = fs::remove_file(&aside);
                moved
            })
        } else {
            Err(err)
        }
    });
    published.map_err(|err| {
        NativeBuildError::Io(anyhow!("moving {} into place: {err}", out_path.display()))
    })
}

/// The native libraries a build links beyond the runtime, and the
/// directories it searches for them.
struct NativeLinks {
    libraries: Vec<String>,
    /// macOS frameworks the declarations name with `kind = "framework"`.
    frameworks: Vec<String>,
    search: Vec<PathBuf>,
    /// Linker driver arguments rustc reported for the `[rust-bindings]`
    /// staticlib, passed through as written after the libraries.
    staticlib_args: Vec<String>,
}

impl NativeLinks {
    /// Links `dependencies` after the first `position` libraries, the
    /// archives that need them.
    fn add_after(&mut self, position: usize, dependencies: crate::native_cmake::LinkDependencies) {
        let mut at = position.min(self.libraries.len());
        for library in dependencies.libraries {
            if !self.libraries[at..].contains(&library) {
                self.libraries.insert(at, library);
                at += 1;
            }
        }
        for framework in dependencies.frameworks {
            if !self.frameworks.contains(&framework) {
                self.frameworks.push(framework);
            }
        }
        for dir in dependencies.search {
            if !self.search.contains(&dir) {
                self.search.push(dir);
            }
        }
    }

    /// The libraries and search directories the foreign declarations of the
    /// program at `entry` name.
    fn foreign(entry: &Path, links: gossamer_driver::ForeignLinks) -> Self {
        Self {
            search: crate::paths::foreign_search_dirs(entry, &links),
            libraries: links.libraries,
            frameworks: links.frameworks,
            staticlib_args: Vec::new(),
        }
    }
}

/// The driver arguments linking `libraries`' frameworks for `lt`: a
/// `-framework` pair each on macOS. A framework exists only there, so naming
/// one for another target is an error the declaration's `#[cfg]` should gate.
fn framework_args(
    lt: &LinkTarget,
    libraries: &NativeLinks,
) -> std::result::Result<Vec<String>, NativeBuildError> {
    if libraries.frameworks.is_empty() {
        return Ok(Vec::new());
    }
    if lt.os != Os::MacOs {
        return Err(NativeBuildError::BackendFailed(format!(
            "framework `{}` links only on macOS; gate its declarations with \
             #[cfg(target_os = \"macos\")]",
            libraries.frameworks.join("`, `")
        )));
    }
    Ok(libraries
        .frameworks
        .iter()
        .flat_map(|name| ["-framework".to_string(), name.clone()])
        .collect())
}

/// The symbol order file `GOS_SYMBOL_ORDER` names, as the native linker
/// reads it, for a native Linux, macOS or Windows link: one symbol name a
/// line, as an ELF or x86-64 COFF object spells it. Apple's ld spells each
/// with a leading underscore, so a copy beside the output carries that
/// spelling.
fn symbol_order(lt: &LinkTarget, out_path: &Path) -> Result<Option<PathBuf>> {
    let Some(path) = std::env::var_os("GOS_SYMBOL_ORDER").map(PathBuf::from) else {
        return Ok(None);
    };
    if lt.is_cross || !matches!(lt.os, Os::Linux | Os::MacOs | Os::Windows) {
        return Ok(None);
    }
    if lt.os != Os::MacOs {
        return Ok(Some(path));
    }
    let names = fs::read_to_string(&path)
        .with_context(|| format!("reading the symbol order {}", path.display()))?;
    let mut spelled = String::with_capacity(names.len() + names.len() / 16);
    for name in names.lines().filter(|l| !l.trim().is_empty()) {
        spelled.push('_');
        spelled.push_str(name.trim());
        spelled.push('\n');
    }
    let copy = out_path.with_extension("order");
    fs::write(&copy, spelled).with_context(|| format!("writing {}", copy.display()))?;
    Ok(Some(copy))
}

/// Hands a POSIX link the symbol order file, if any, and tells whether the
/// linker takes it. An order file lays the functions it names out first and
/// together, so the code a program runs fills few pages. lld and Apple's ld
/// read one; mold and GNU ld do not.
fn pass_symbol_order(
    cmd: &mut std::process::Command,
    lt: &LinkTarget,
    out_path: &Path,
) -> std::result::Result<bool, NativeBuildError> {
    let Some(order) = symbol_order(lt, out_path).map_err(NativeBuildError::Io)? else {
        return Ok(false);
    };
    if lt.os == Os::MacOs {
        cmd.arg(format!("-Wl,-order_file,{}", order.display()));
        return Ok(true);
    }
    let Some(args) = lld_driver_args() else {
        return Ok(false);
    };
    cmd.args(args);
    cmd.arg(format!("-Wl,--symbol-ordering-file={}", order.display()));
    // Names the code no longer has are left out, not an error.
    cmd.arg("-Wl,--no-warn-symbol-ordering");
    Ok(true)
}

/// The `cc` arguments that link with lld, which reads a symbol order file:
/// the `ld.lld` on the PATH, or else the one a Rust toolchain ships in its
/// `gcc-ld` directory, selected as rustc selects it. Without either, warns
/// and answers `None`: the program links unordered.
fn lld_driver_args() -> Option<Vec<String>> {
    let use_lld = "-fuse-ld=lld".to_string();
    if which::which("ld.lld").is_ok() {
        return Some(vec![use_lld]);
    }
    let gcc_ld = rustc_sysroot().ok().map(|sysroot| {
        sysroot
            .join("lib")
            .join("rustlib")
            .join(gossamer_driver::TargetTriple::host().as_str())
            .join("bin")
            .join("gcc-ld")
    });
    if let Some(dir) = gcc_ld.filter(|dir| dir.join("ld.lld").exists()) {
        return Some(vec![format!("-B{}", dir.display()), use_lld]);
    }
    eprintln!(
        "warning: GOS_SYMBOL_ORDER needs lld, and there is no ld.lld on the PATH or in a \
         Rust toolchain; linking without the order file, so the code the program runs is \
         spread over more pages. Install lld to lay it out."
    );
    None
}

/// Whether a native Linux host link uses mold, when it is installed and
/// resolves the link's libraries where the platform linker would.
fn links_with_mold(lt: &LinkTarget, libraries: &NativeLinks) -> bool {
    !lt.is_cross
        && lt.os == Os::Linux
        && mold_resolves_like_the_platform_linker(libraries)
        && which::which("mold").is_ok()
}

/// Whether mold finds every library this link names where the platform
/// linker would. mold searches only the directories the driver passes, while
/// GNU ld adds built-in ones (`/usr/local/lib` among them) that the dynamic
/// loader also reads, so a link naming a library of the program's own takes
/// the platform linker and resolves it where `gos run` loads it from.
fn mold_resolves_like_the_platform_linker(libraries: &NativeLinks) -> bool {
    libraries.libraries.is_empty()
}

/// The archives a native link takes beyond the runtime: the
/// `[rust-bindings]` staticlib and, when collecting PGO profiles, the
/// profile runtime. The staticlib's own native libraries join `libraries`.
fn extra_link_archives(
    input_path: &Path,
    opts: LinkOptions,
    static_musl: bool,
    lt: &LinkTarget,
    pgo: &PgoLinkConfig,
    libraries: &mut NativeLinks,
) -> std::result::Result<LinkArchives, NativeBuildError> {
    // The bindings staticlib must match the main link's libc and arch:
    // a static-musl link cannot take a glibc-built archive (undefined
    // __res_init / open64 / gnu_get_libc_version), and a cross link
    // cannot take host-arch objects. Build the bindings for the target.
    let bindings_target: Option<String> = if static_musl {
        Some(musl_triple_for_arch(lt.arch).to_string())
    } else if lt.is_cross {
        Some(lt.triple.clone())
    } else {
        None
    };
    // A release program links its bindings and the runtime as one Rust unit.
    let bindings = build_static_bindings_lib(
        input_path,
        opts.release,
        BindingsRuntime {
            inside: opts.release,
            frame_pointers: wants_frame_pointers(input_path, opts),
        },
        bindings_target.as_deref(),
        libraries,
    )
    .map_err(|err| NativeBuildError::LinkerMissing(format!("rust-bindings staticlib: {err}")))?;
    let mut extra = LinkArchives::default();
    if let Some(bindings) = bindings {
        if bindings.runtime {
            extra.runtime = Some(bindings.archive);
        } else {
            extra.archives.push(bindings.archive);
        }
        extra.inputs = bindings.inputs;
    }
    // PGO collect mode: the LLVM mid-end emits instrumented IR that
    // calls `__llvm_profile_write_file()` on exit. That symbol lives
    // in `libclang_rt.profile-x86_64.a`; without it the link fails
    // with undefined reference. We locate the archive next to the
    // LLVM toolchain and splice it into the link as an extra archive.
    if pgo.collect_path.is_some() && opts.release {
        if let Some(proflib) = find_clang_rt_profile() {
            extra.archives.push(proflib);
        }
    }
    Ok(extra)
}

/// The archives a native link takes beyond the runtime, with the files the
/// `[rust-bindings]` archive was built from.
#[derive(Default)]
struct LinkArchives {
    archives: Vec<PathBuf>,
    inputs: Vec<PathBuf>,
    /// The `[rust-bindings]` archive, when it holds the runtime the link
    /// takes in place of the toolchain's.
    runtime: Option<PathBuf>,
}

/// A built `[rust-bindings]` staticlib and the files it was built from.
pub(crate) struct BuiltBindings {
    pub(crate) archive: PathBuf,
    pub(crate) inputs: Vec<PathBuf>,
    /// The archive holds the Gossamer runtime too.
    pub(crate) runtime: bool,
}

/// Compiles the `[native]` sources of the program at `input_path` for
/// `target` and puts their archives ahead of the libraries the program's
/// declarations name, which that C may call. Answers the files the
/// compilation read.
fn link_native_sources(
    input_path: &Path,
    target: Option<&str>,
    libraries: &mut NativeLinks,
) -> std::result::Result<Vec<PathBuf>, NativeBuildError> {
    let native = crate::native_sources::archives(input_path, target)
        .map_err(|err| NativeBuildError::BackendFailed(format!("{err:#}")))?;
    let count = native.archives.len();
    for (index, archive) in native.archives.into_iter().enumerate() {
        libraries.search.insert(index, archive.dir);
        libraries.libraries.insert(index, archive.name);
    }
    libraries.add_after(count, native.dependencies);
    Ok(native.inputs)
}

/// The program a native build compiles: its unit name, entry file, and the
/// executable it writes.
struct BuildPaths<'a> {
    unit_name: &'a str,
    input: &'a PathBuf,
    out: &'a PathBuf,
}

fn try_native_build(
    paths: &BuildPaths<'_>,
    opts: LinkOptions,
    target: Option<&str>,
    checked: gossamer_driver::CheckedFrontend,
    program_end: usize,
    timings: &mut BuildTimings,
) -> std::result::Result<NativeBuildOutcome, NativeBuildError> {
    let lt = resolve_link_target(target);
    let links = gossamer_driver::foreign_link_libraries(&checked.sf, program_end);
    // Rust bindings are native code built for the C library `gos run` calls
    // into, as the program's own foreign declarations are.
    let links_declares_foreign = links.declares_foreign || links_rust_bindings(paths.input);
    let mut libraries = NativeLinks::foreign(paths.input, links);
    let tmp_dir = std::env::temp_dir().join(format!(
        "gos-build-{}-{}",
        std::process::id(),
        paths.unit_name
    ));
    fs::create_dir_all(&tmp_dir)
        .map_err(|err| NativeBuildError::Io(anyhow!("creating {}: {err}", tmp_dir.display())))?;
    // Decide the final link shape before codegen. LLVM's tiny-copy policy is
    // intentionally scoped to static musl, where it was measured; macOS,
    // Windows, and dynamic Linux keep LLVM's normal loop idiom recognition.
    // A program's own foreign declarations are resolved for the C library
    // `gos run` calls into (`target_env`), the platform's shared one, which a
    // static musl link would replace; such a host release takes the dynamic
    // link. A musl target asked for by name stays static.
    if lt.env != Env::Musl && !lt.is_cross {
        warn_if_static_musl_unavailable(opts);
    }
    let static_musl =
        lt.env == Env::Musl || (!lt.is_cross && opts.want_static_musl() && !links_declares_foreign);
    let phase_started = Instant::now();
    let (object_paths, object_triple) = emit_native_objects(
        paths.unit_name,
        &tmp_dir,
        opts.release,
        static_musl,
        checked,
        timings,
    )?;
    timings.codegen = phase_started.elapsed();
    profile_rss_stage("build_backend_emitted");
    // Static-musl is chosen for a cross musl target (musl links
    // statically by construction) or for a host release that opted in.
    let pgo = pgo_link_config();
    let LinkArchives {
        archives: extra_archives,
        inputs: bindings_inputs,
        runtime: bindings_runtime,
    } = extra_link_archives(paths.input, opts, static_musl, &lt, &pgo, &mut libraries)?;
    let runtime_lib = if let Some(archive) = bindings_runtime {
        archive
    } else if wants_frame_pointers(paths.input, opts) {
        let target = if static_musl {
            Some(musl_triple_for_arch(lt.arch))
        } else {
            lt.is_cross.then_some(lt.triple.as_str())
        };
        frame_pointer_runtime_lib(target)?
    } else if static_musl {
        find_runtime_lib_for_target(musl_triple_for_arch(lt.arch))?
    } else if lt.is_cross {
        find_runtime_lib_for_target(&lt.triple)?
    } else {
        find_runtime_lib()?
    };
    let mut native_inputs = if links_declares_foreign {
        let native_target = if static_musl {
            Some(musl_triple_for_arch(lt.arch))
        } else {
            lt.is_cross.then_some(lt.triple.as_str())
        };
        link_native_sources(paths.input, native_target, &mut libraries)?
    } else {
        Vec::new()
    };
    native_inputs.extend(bindings_inputs);
    if std::env::var_os("GOS_LINK_VERBOSE").is_some() {
        eprintln!("gos build: runtime lib: {}", runtime_lib.display());
        eprintln!("gos build: objects: {object_paths:?}");
        eprintln!("gos build: extra archives: {extra_archives:?}");
    }
    // Windows-MSVC is the only PE path and never a cross target (we
    // refuse non-Linux cross targets earlier). Key it off the host
    // build env so a Windows-GNU `gos` keeps the mingw `link_posix`
    // path it uses today.
    ensure_output_dir(paths.out)?;
    let phase_started = Instant::now();
    let inputs = LinkInputs {
        objects: &object_paths,
        runtime_lib: &runtime_lib,
        extra_archives: &extra_archives,
        libraries: &libraries,
    };
    let link_result = link_executable(&lt, &inputs, paths.out, opts, static_musl);
    timings.link = phase_started.elapsed();
    // Keep the per-build temp dir (objects + IR) when dumping IR or when
    // explicitly preserving artifacts for post-mortem inspection on a
    // platform the developer can't reproduce locally.
    let keep_artifacts = std::env::var_os("GOS_LLVM_DUMP").is_some()
        || std::env::var_os("GOS_KEEP_BUILD_ARTIFACTS").is_some();
    if !keep_artifacts {
        let _ = fs::remove_dir_all(&tmp_dir);
    }
    let _ = paths.input;
    link_result.map(|()| {
        if let Some(profile_path) = pgo.collect_path.as_deref() {
            print_pgo_collect_instructions(paths.out, profile_path);
        }
        NativeBuildOutcome {
            size: fs::metadata(paths.out).map_or(0, |m| m.len()),
            note: artifact_note(object_triple.as_deref(), static_musl, &pgo),
            native_inputs,
        }
    })
}

/// The parenthesised note a finished build prints after its path: the triple
/// the binary is linked for and how it was linked.
fn artifact_note(object_triple: Option<&str>, static_musl: bool, pgo: &PgoLinkConfig) -> String {
    format!(
        "target {triple}{tag}{pgo}",
        triple =
            object_triple.map_or_else(|| "unknown".to_string(), |t| linked_triple(t, static_musl)),
        tag = if static_musl { ", static-musl" } else { "" },
        pgo = if pgo.collect_path.is_some() {
            ", pgo-collect"
        } else if pgo.profile {
            ", pgo-guided"
        } else {
            ""
        },
    )
}

struct PgoLinkConfig {
    collect_path: Option<PathBuf>,
    profile: bool,
}

fn pgo_link_config() -> PgoLinkConfig {
    let mode = gossamer_codegen_llvm::pgo_mode();
    match mode.as_ref() {
        Some(gossamer_codegen_llvm::PgoMode::Collect(path)) => PgoLinkConfig {
            collect_path: Some(path.clone()),
            profile: false,
        },
        Some(gossamer_codegen_llvm::PgoMode::Profile(_)) => PgoLinkConfig {
            collect_path: None,
            profile: true,
        },
        None => PgoLinkConfig {
            collect_path: std::env::var_os("GOS_PGO_COLLECT").map(PathBuf::from),
            profile: std::env::var_os("GOS_PGO_PROFILE").is_some(),
        },
    }
}

fn print_pgo_collect_instructions(binary: &Path, profile_path: &Path) {
    eprintln!("pgo: instrumented binary at {}", binary.display());
    eprintln!("pgo: run it, then:");
    eprintln!(
        "      llvm-profdata merge -output=default.profdata {}",
        profile_path.display()
    );
    eprintln!("      gos build --release --pgo-profile default.profdata [PATH]");
}

fn warn_if_pgo_profile_is_stale(source: &Path) {
    let Some(gossamer_codegen_llvm::PgoMode::Profile(profile)) = gossamer_codegen_llvm::pgo_mode()
    else {
        return;
    };
    let (Ok(profile_meta), Ok(source_meta)) = (fs::metadata(&profile), fs::metadata(source)) else {
        return;
    };
    let (Ok(profile_time), Ok(source_time)) = (profile_meta.modified(), source_meta.modified())
    else {
        return;
    };
    if pgo_profile_is_stale(profile_time, source_time) {
        eprintln!(
            "pgo: warning: profile {} predates source {}; rebuild it or verify it is intentional",
            profile.display(),
            source.display()
        );
    }
}

fn pgo_profile_is_stale(
    profile_time: std::time::SystemTime,
    source_time: std::time::SystemTime,
) -> bool {
    profile_time < source_time
}

/// Locates the compiler-rt profile runtime of the LLVM that emits the
/// instrumented IR (`GOS_PGO_COLLECT`). The runtime exports
/// `__llvm_profile_write_file`, which that IR calls on exit, and its raw
/// profile format must match that LLVM's major.
fn find_clang_rt_profile() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("GOS_LLVM_PROFILE_RT") {
        return Some(PathBuf::from(path));
    }
    let arch = if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        return None;
    };
    // Apple's compiler-rt names one universal archive per OS; Linux, FreeBSD,
    // and Windows name one per arch in the OS directory, or a plain name in a
    // per-target-triple directory when LLVM is built with per-target runtimes
    // (FreeBSD's packages name that directory `x86_64-portbld-freebsd<release>`).
    let (os_subdir, os_name, triple_os, triple_name) = if cfg!(target_os = "linux") {
        (
            "linux",
            format!("libclang_rt.profile-{arch}.a"),
            "linux",
            "libclang_rt.profile.a",
        )
    } else if cfg!(target_os = "macos") {
        (
            "darwin",
            "libclang_rt.profile_osx.a".to_string(),
            "darwin",
            "",
        )
    } else if cfg!(target_os = "windows") {
        (
            "windows",
            format!("clang_rt.profile-{arch}.lib"),
            "windows",
            "clang_rt.profile.lib",
        )
    } else if cfg!(target_os = "freebsd") {
        (
            "freebsd",
            format!("libclang_rt.profile-{arch}.a"),
            "freebsd",
            "libclang_rt.profile.a",
        )
    } else {
        return None;
    };

    let runtime_dirs = gossamer_codegen_llvm::clang_runtime_dirs();
    let found = runtime_dirs.iter().find_map(|dir| {
        let in_os_dir = dir.join(os_subdir).join(&os_name);
        if in_os_dir.is_file() {
            return Some(in_os_dir);
        }
        if triple_name.is_empty() {
            return None;
        }
        std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let candidate = entry.path().join(triple_name);
            (name.starts_with(&format!("{arch}-"))
                && name.contains(triple_os)
                && candidate.is_file())
            .then_some(candidate)
        })
    });
    if found.is_none() {
        eprintln!(
            "pgo: warning: {os_name} not found under the LLVM that gos uses - the instrumented \
             binary may fail to link.\n\
             Install that LLVM's compiler-rt profile component, or point GOS_LLVM_PROFILE_RT \
             at the archive."
        );
    }
    found
}

/// Symbols an ELF link must pull from its archives though no object names
/// them. LLVM leaves the profile runtime's exit hook to the linker on ELF targets,
/// the way clang's driver passes `-u __llvm_profile_runtime`.
fn elf_forced_symbols(opts: LinkOptions) -> &'static [&'static str] {
    if opts.release && pgo_link_config().collect_path.is_some() {
        &["__llvm_profile_runtime"]
    } else {
        &[]
    }
}

/// Builds the per-project `libgos_static_bindings.a` if the
/// project declares `[rust-bindings]`, recording the native libraries it
/// needs in `libraries`. `None` when bindings are absent.
fn build_static_bindings_lib(
    entry: &Path,
    release: bool,
    runtime: BindingsRuntime,
    cargo_target: Option<&str>,
    libraries: &mut NativeLinks,
) -> std::result::Result<Option<BuiltBindings>, gossamer_driver::BindingBuildError> {
    use gossamer_driver::{BindingProfile, StaticBindingsLib};

    let project = crate::paths::project_context_for_entry(entry);
    // A malformed manifest must not silently degrade to "no bindings".
    let Some(manifest_result) = project.binding_manifest() else {
        return Ok(None);
    };
    let manifest = match manifest_result {
        Ok(m) => m,
        Err(err) => {
            return Err(gossamer_driver::BindingBuildError::Manifest(
                err.to_string(),
            ));
        }
    };
    if manifest.rust_bindings.is_empty() {
        return Ok(None);
    }
    let manifest_dir = project.manifest_dir().unwrap_or_else(|| PathBuf::from("."));
    let profile = if release {
        BindingProfile::Release
    } else {
        BindingProfile::Debug
    };
    let Some(lib) = StaticBindingsLib::from_manifest(&manifest, &manifest_dir, profile)
        .map_err(gossamer_driver::BindingBuildError::Io)?
    else {
        return Ok(None);
    };
    let lib = lib
        .with_cargo_target(cargo_target.map(str::to_string))
        .with_runtime(runtime.inside)
        .with_frame_pointers(runtime.frame_pointers)
        .with_runtime_features(&runtime_features());
    let built = lib.ensure_built()?;
    libraries.staticlib_args = built.native_libs;
    libraries.search.extend(built.search);
    Ok(Some(BuiltBindings {
        archive: built.archive,
        inputs: built.inputs,
        runtime: runtime.inside,
    }))
}

/// Whether a `[rust-bindings]` archive holds the runtime, and how that runtime
/// is built.
#[derive(Clone, Copy)]
pub(crate) struct BindingsRuntime {
    /// The archive holds the runtime, which the link takes in place of the
    /// toolchain's.
    pub(crate) inside: bool,
    /// That runtime is built with frame pointers.
    pub(crate) frame_pointers: bool,
}

/// Whether the program at `file` links a runtime built with frame pointers,
/// so CPU and heap profiles follow stacks through runtime code: asked for by
/// `--frame-pointers` or by the project's `frame-pointers = true`.
pub(crate) fn wants_frame_pointers(file: &Path, opts: LinkOptions) -> bool {
    opts.runtime == RuntimeBuild::FramePointers
        || gossamer_pkg::manifest::find_manifest(file)
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|text| gossamer_pkg::manifest::Manifest::parse(&text).ok())
            .is_some_and(|manifest| manifest.project.frame_pointers)
}

/// The runtime crate's features this toolchain's runtime archive was built
/// with, which a runtime built from source for the same programs takes too.
fn runtime_features() -> Vec<&'static str> {
    let mut features = Vec::new();
    if cfg!(feature = "inline-vec-words-8") {
        features.push("inline-vec-words-8");
    }
    features
}

/// The runtime archive built with frame pointers for `target` (the host when
/// `None`), built from this toolchain's sources on first use.
pub(crate) fn frame_pointer_runtime_lib(
    target: Option<&str>,
) -> std::result::Result<PathBuf, NativeBuildError> {
    gossamer_driver::runtime_archive::frame_pointer_runtime(target, &runtime_features())
        .map_err(|err| NativeBuildError::LinkerMissing(err.to_string()))
}

/// Renders a `Command` as a single readable line (program + args) for
/// `GOS_LINK_VERBOSE` diagnostics. Not shell-escaped - meant for a
/// human reading why a link succeeded or failed, not re-execution.
fn render_command(cmd: &std::process::Command) -> String {
    let mut s = cmd.get_program().to_string_lossy().into_owned();
    for arg in cmd.get_args() {
        s.push(' ');
        s.push_str(&arg.to_string_lossy());
    }
    s
}

/// Prints the resolved link command to stderr when `GOS_LINK_VERBOSE`
/// is set. The exact `cc`/linker line + libraries is the single most
/// useful artifact when a native link fails on a platform the
/// developer can't reproduce locally (e.g. the `-ldl`/mingw break).
fn trace_link_command(cmd: &std::process::Command) {
    if std::env::var_os("GOS_LINK_VERBOSE").is_some() {
        eprintln!("gos build: link: {}", render_command(cmd));
    }
}

/// Appends the system libraries a target's executable links against after
/// the program's own archives, so a single-pass linker resolves the runtime's
/// references to them.
fn push_system_libraries(cmd: &mut std::process::Command, lt: &LinkTarget, opts: LinkOptions) {
    cmd.args(system_libraries(lt));
    // The Windows-MSVC path links via `link.exe` (`link_windows_msvc`) and
    // never reaches here.
    if lt.os == Os::Windows {
        cmd.args(mingw_reproducible_link_flags(
            gossamer_codegen_llvm::reproducible_enabled(),
        ));
        cmd.arg(mingw_stack_reserve_flag());
        cmd.args(mingw_subsystem_flags(opts.windows_subsystem));
    }
}

/// Where the host's package manager installs libraries the system `cc` does
/// not search: FreeBSD ports and packages install under `$LOCALBASE`
/// (`/usr/local`), which the runtime loader reads but the linker does not.
fn package_library_dir(lt: &LinkTarget) -> Option<PathBuf> {
    if lt.os != Os::FreeBsd || lt.is_cross {
        return None;
    }
    let base =
        std::env::var_os("LOCALBASE").map_or_else(|| PathBuf::from("/usr/local"), PathBuf::from);
    Some(base.join("lib"))
}

/// The system libraries a native link names after the program's archives, as
/// `cc` driver arguments.
///
/// A link for the toolchain's own OS names what rustc reported the runtime
/// archive needs when the build script compiled it; another OS's link names
/// that OS's known set.
fn system_libraries(lt: &LinkTarget) -> Vec<String> {
    if lt.os == host_os() && lt.os != Os::Windows {
        let recorded: Vec<String> = option_env!("GOSSAMER_RUNTIME_NATIVE_LIBS")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        if !recorded.is_empty() {
            return recorded;
        }
    }
    let known: &[&str] = match lt.os {
        // Windows-GNU `gos` drives mingw's `cc` directly, so it names the Win32
        // import libraries the Rust runtime references but mingw's default specs
        // do not link: ws2_32 (mio sockets), bcrypt/advapi32 (getrandom), userenv
        // (home directory), ntdll (std internals).
        Os::Windows => &[
            "-lpthread",
            "-lm",
            "-lws2_32",
            "-lbcrypt",
            "-ladvapi32",
            "-luserenv",
            "-lntdll",
        ],
        // `-ldl` exists only on glibc; macOS folds `dl*` into libSystem.
        Os::Linux => &["-lpthread", "-ldl", "-lm"],
        // The runtime reads the local time zone through CoreFoundation.
        Os::MacOs | Os::Ios => &["-lpthread", "-lm", "-framework", "CoreFoundation"],
        Os::FreeBsd => &[
            "-lexecinfo",
            "-lpthread",
            "-lgcc_s",
            "-lc",
            "-lm",
            "-lrt",
            "-lutil",
        ],
        Os::Android | Os::NetBsd | Os::OpenBsd | Os::Wasi | Os::Unknown => &["-lpthread", "-lm"],
    };
    known.iter().map(ToString::to_string).collect()
}

/// POSIX/macOS link path. On Linux release builds with the rustup
/// musl target installed and `--dynamic` not set, this routes through
/// `link_posix_static_musl` to produce a fully static binary.
/// Otherwise drives the host `cc` (or `$CC`) for a dynamic-glibc
/// link. macOS always takes the dynamic path (libSystem can't be
/// statically linked, by Apple policy).
fn link_posix(
    lt: &LinkTarget,
    object_paths: &[PathBuf],
    runtime_lib: &Path,
    extra_archives: &[PathBuf],
    libraries: &NativeLinks,
    out_path: &Path,
    opts: LinkOptions,
) -> std::result::Result<(), NativeBuildError> {
    // An OS-crossing link (a macOS / Windows host targeting Linux)
    // cannot use the host `cc` / `ld` to emit a foreign-OS ELF, so it
    // drives rustup's `ld.lld` against a target sysroot. musl targets
    // never reach here - they take the self-contained static path,
    // which needs no sysroot on any host.
    if lt.is_cross && host_os() != lt.os {
        return link_cross_gnu_lld(
            lt,
            object_paths,
            runtime_lib,
            extra_archives,
            libraries,
            out_path,
            opts,
        );
    }

    let cc = if lt.is_cross {
        cross_cc(lt)
    } else {
        host_c_driver()
    };
    let mut cmd = std::process::Command::new(&cc);
    if lt.os == Os::MacOs {
        configure_macos_link_command(&mut cmd);
        // ld-prime keeps a small default optimization set when no `-O` is
        // supplied. Make the profile contract explicit independently of
        // symbol stripping, which `-g` may disable.
        cmd.args(macos_link_optimisation_flag(opts, AppleLinker::of(&cc)));
    }
    // Prefer mold for a native Linux host link only; a cross gcc driver
    // selects its own target linker, so mold here would target the host.
    // macOS keeps Apple's `ld`: it ships with the SDK and reads that SDK's
    // `.tbd` library stubs, whose target list moves with each release
    // faster than another linker's stub reader follows.
    let ordered = pass_symbol_order(&mut cmd, lt, out_path)?;
    if !ordered && links_with_mold(lt, libraries) {
        cmd.arg("-fuse-ld=mold");
    }
    for p in object_paths {
        cmd.arg(p);
    }
    cmd.arg(runtime_lib);
    for archive in extra_archives {
        cmd.arg(archive);
    }
    if lt.os.is_elf_unix() {
        for symbol in elf_forced_symbols(opts) {
            cmd.arg(format!("-Wl,-u,{symbol}"));
        }
    }
    for dir in &libraries.search {
        cmd.arg(format!("-L{}", dir.display()));
    }
    if let Some(dir) = package_library_dir(lt) {
        cmd.arg(format!("-L{}", dir.display()));
    }
    for library in &libraries.libraries {
        cmd.arg(format!("-l{library}"));
    }
    cmd.args(framework_args(lt, libraries)?);
    cmd.args(&libraries.staticlib_args);
    cmd.arg("-o").arg(out_path);
    push_system_libraries(&mut cmd, lt, opts);
    if !extra_archives.is_empty() {
        // A `[rust-bindings]` archive linked beside the runtime's carries a
        // Rust standard library of its own, and the two define the same
        // unmangled std symbols, so the linker keeps the first definition.
        // macOS `ld64` doesn't accept the GNU-ld spelling - the equivalent
        // there is `-Wl,-multiply_defined,suppress`.
        if lt.os == Os::MacOs {
            cmd.arg("-Wl,-multiply_defined,suppress");
        } else {
            cmd.arg("-Wl,--allow-multiple-definition");
        }
    }
    // Dead-code removal is independent of debug info: dropping unreachable
    // sections leaves the DWARF describing the reachable ones intact, so a
    // `-g` binary is stripped of the unused runtime surface too.
    // `-dead_strip` is atom-based: it removes unreachable code AND data
    // atoms, so every local rodata atom the codegen relies on must carry
    // `N_NO_DEAD_STRIP` (see `IntrinsicContext::intern_string`).
    if lt.os == Os::MacOs {
        cmd.arg("-Wl,-dead_strip");
    } else {
        cmd.arg("-Wl,--gc-sections");
    }
    if opts.want_strip() && lt.os != Os::MacOs {
        // Drop DWARF debug sections but keep the symbol table: panic
        // traces, SIGQUIT dumps, and profiles name frames through it.
        // `finish_executable` then trims it to the names those print.
        cmd.arg("-Wl,--strip-debug");
    }
    if lt.os.is_elf_unix() {
        // Assembler temporaries (`.L*`) and the CRT's local labels name no
        // function, so no trace or profile reads them; named local
        // functions, which traces do read, are kept.
        cmd.arg("-Wl,--discard-locals");
        if !opts.want_strip() {
            // gdb and lldb read compressed debug sections directly.
            cmd.arg("-Wl,--compress-debug-sections=zlib");
        }
    }
    if lt.os == Os::Linux
        && lt.env == Env::Gnu
        && !lt.is_cross
        && host_glibc_reads_relr()
        && (ordered || links_with_mold(lt, libraries) || linker_packs_relative_relocs(&cc))
    {
        // Packed relative relocations keep the binary position independent
        // at a fraction of the relocation size. The linker records a
        // `GLIBC_ABI_DT_RELR` requirement, so a loader older than 2.36
        // refuses the binary rather than misreading it.
        cmd.arg("-Wl,-z,pack-relative-relocs");
    }
    trace_link_command(&cmd);
    match cmd.status() {
        Ok(s) if s.success() => {
            set_executable(out_path).map_err(NativeBuildError::Io)?;
            Ok(())
        }
        Ok(s) => Err(NativeBuildError::LinkerFailed(format!(
            "{cc} exited with {s}"
        ))),
        Err(err) => Err(NativeBuildError::LinkerMissing(format!("{cc}: {err}"))),
    }
}

/// Whether this host's glibc loads packed relative relocations (`DT_RELR`),
/// which it does from 2.36 on. Read from `ldd --version`, whose first line
/// ends in the glibc version; any other answer reads as no.
/// Whether the linker `cc` drives packs relative relocations for this
/// host's architecture. GNU ld lists `-z pack-relative-relocs` among its
/// options only for targets it implements it for, and elsewhere warns that it
/// ignores the option on every link.
fn linker_packs_relative_relocs(cc: &str) -> bool {
    static PACKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PACKS.get_or_init(|| {
        std::process::Command::new(cc)
            .arg("-Wl,--help")
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|output| {
                String::from_utf8_lossy(&output.stdout).contains("pack-relative-relocs")
            })
    })
}

fn host_glibc_reads_relr() -> bool {
    static READS_RELR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *READS_RELR.get_or_init(|| {
        let Ok(output) = std::process::Command::new("ldd").arg("--version").output() else {
            return false;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let Some(first) = text.lines().next() else {
            return false;
        };
        if !first.contains("GLIBC") && !first.contains("GNU libc") {
            return false;
        }
        glibc_version_reads_relr(first.rsplit(' ').next().unwrap_or(""))
    })
}

/// Whether a glibc version string (`2.39`) is 2.36 or later.
fn glibc_version_reads_relr(version: &str) -> bool {
    let mut parts = version.trim().split('.').map(str::parse::<u32>);
    match (parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= (2, 36),
        _ => false,
    }
}

fn configure_macos_link_command(command: &mut std::process::Command) {
    let deployment_target = gossamer_driver::macos_deployment::effective_deployment_target();
    configure_macos_link_command_with_target(command, &deployment_target);
}

fn configure_macos_link_command_with_target(
    command: &mut std::process::Command,
    deployment_target: &str,
) {
    gossamer_driver::macos_deployment::set_command_deployment_target(command, deployment_target);
    command.arg(format!("-mmacosx-version-min={deployment_target}"));
}

/// OS-crossing gnu-dynamic link (a macOS / Windows host targeting
/// Linux). The host toolchain cannot emit a Linux ELF, so this drives
/// rustup's `ld.lld` against a user-supplied glibc sysroot
/// (`GOS_CROSS_SYSROOT`). musl targets do not take this path - they
/// link statically against rustup's self-contained CRT, which needs no
/// sysroot on any host, so a clear error steers the user there when no
/// sysroot is supplied.
fn link_cross_gnu_lld(
    lt: &LinkTarget,
    object_paths: &[PathBuf],
    runtime_lib: &Path,
    extra_archives: &[PathBuf],
    libraries: &NativeLinks,
    out_path: &Path,
    opts: LinkOptions,
) -> std::result::Result<(), NativeBuildError> {
    let Some(sysroot) = std::env::var_os("GOS_CROSS_SYSROOT") else {
        return Err(NativeBuildError::LinkerMissing(format!(
            "cross-linking the gnu-dynamic target `{triple}` from this host \
             needs a target glibc sysroot. Set GOS_CROSS_SYSROOT to an {arch} \
             Linux sysroot, or target `{musl}` instead (musl links statically \
             with no sysroot, on any host).",
            triple = lt.triple,
            arch = lt.arch,
            musl = musl_triple_for_arch(lt.arch),
        )));
    };
    let (linker, flavor_args) = locate_host_lld()?;
    let sysroot = PathBuf::from(sysroot);
    let mut cmd = std::process::Command::new(&linker);
    cmd.args(flavor_args)
        .arg("--sysroot")
        .arg(&sysroot)
        // Emit `.eh_frame_hdr` so the unwinder can locate FDEs through
        // `dl_iterate_phdr` for panic / SIGQUIT backtraces.
        .arg("--eh-frame-hdr")
        .arg("-o")
        .arg(out_path);
    for p in object_paths {
        cmd.arg(p);
    }
    cmd.arg(runtime_lib);
    for archive in extra_archives {
        cmd.arg(archive);
    }
    for symbol in elf_forced_symbols(opts) {
        cmd.arg("-u").arg(symbol);
    }
    for dir in &libraries.search {
        cmd.arg(format!("-L{}", dir.display()));
    }
    for library in &libraries.libraries {
        cmd.arg(format!("-l{library}"));
    }
    cmd.args(&libraries.staticlib_args);
    cmd.arg("-lc").arg("-lpthread").arg("-ldl").arg("-lm");
    if !extra_archives.is_empty() {
        cmd.arg("--allow-multiple-definition");
    }
    cmd.arg("--gc-sections");
    if opts.want_strip() {
        cmd.arg("--strip-debug");
    }
    trace_link_command(&cmd);
    match cmd.status() {
        Ok(s) if s.success() => {
            set_executable(out_path).map_err(NativeBuildError::Io)?;
            Ok(())
        }
        Ok(s) => Err(NativeBuildError::LinkerFailed(format!(
            "{} exited with {s}",
            linker.display()
        ))),
        Err(err) => Err(NativeBuildError::LinkerMissing(format!(
            "{}: {err}",
            linker.display()
        ))),
    }
}

/// Static-musl link path - invokes the rustup-shipped lld (see
/// [`locate_host_lld`]) against rustup's self-contained musl
/// CRT/libc/libunwind for the *target's* arch. Produces a statically-linked
/// ELF that runs on any Linux host of that arch regardless of glibc/musl
/// install or version. It is a host tool and emits ELF for any arch from
/// the input objects, so this path is the
/// host-agnostic cross route: any host with the target's rustup musl
/// CRT installed can produce the binary. The runtime archive is
/// resolved by the caller (baked for the host arch, or per-target for a
/// cross build); here we invoke the linker directly so we don't need
/// `cc` to know about musl.
fn link_posix_static_musl(
    lt: &LinkTarget,
    object_paths: &[PathBuf],
    runtime_lib: &Path,
    extra_archives: &[PathBuf],
    libraries: &NativeLinks,
    out_path: &Path,
    opts: LinkOptions,
) -> std::result::Result<(), NativeBuildError> {
    let sysroot = rustc_sysroot()?;
    let target_musl = musl_triple_for_arch(lt.arch);
    let self_contained = musl_self_contained_dir(&sysroot, target_musl);
    if !self_contained.exists() {
        return Err(NativeBuildError::LinkerMissing(format!(
            "musl self-contained dir not found: {}; \
             try `rustup target add {target_musl}` \
             or pass `--dynamic` to `gos build --release`",
            self_contained.display(),
        )));
    }
    let (linker, flavor_args) = locate_host_lld()?;

    let mut cmd = std::process::Command::new(&linker);
    cmd.args(flavor_args)
        .arg("--static")
        // Emit `.eh_frame_hdr` + the `PT_GNU_EH_FRAME` program header.
        // The unwinder (`_Unwind_Backtrace`, used by the `backtrace`
        // crate for panic / SIGQUIT traces) locates FDEs through this
        // index via `dl_iterate_phdr`; without it the table-driven
        // unwind finds nothing and a backtrace yields zero frames.
        // The `cc`-driven dynamic link path passes this implicitly;
        // invoking `ld.lld` directly here does not, so it is explicit.
        .arg("--eh-frame-hdr")
        .arg("-o")
        .arg(out_path)
        .arg(self_contained.join("crt1.o"))
        .arg(self_contained.join("crti.o"));
    for p in object_paths {
        cmd.arg(p);
    }
    cmd.arg(runtime_lib);
    for archive in extra_archives {
        cmd.arg(archive);
    }
    for symbol in elf_forced_symbols(opts) {
        cmd.arg("-u").arg(symbol);
    }
    // A static link reads `lib<name>.a`; the linker names any it cannot find.
    // musl's `libc.a` holds what glibc splits into these libraries, and the
    // self-contained `libunwind.a` named below is the `unwind` rustc reports.
    for dir in &libraries.search {
        cmd.arg(format!("-L{}", dir.display()));
    }
    let staticlib_libraries = libraries
        .staticlib_args
        .iter()
        .filter_map(|arg| arg.strip_prefix("-l"));
    for library in libraries
        .libraries
        .iter()
        .map(String::as_str)
        .chain(staticlib_libraries)
    {
        if !matches!(
            library,
            "c" | "m" | "pthread" | "dl" | "rt" | "util" | "unwind"
        ) {
            cmd.arg(format!("-l{library}"));
        }
    }
    cmd.arg(self_contained.join("libc.a"))
        .arg(self_contained.join("libunwind.a"))
        .arg(self_contained.join("crtn.o"));
    if !extra_archives.is_empty() {
        cmd.arg("--allow-multiple-definition");
    }
    cmd.arg("--gc-sections");
    if opts.want_strip() {
        // Keep `.symtab` for the reports that name frames through it;
        // only drop DWARF debug sections. See the matching note in
        // `link_posix`.
        cmd.arg("--strip-debug");
    } else {
        cmd.arg("--compress-debug-sections=zlib");
    }
    // As in `link_posix`: temporaries name nothing a trace reads.
    cmd.arg("--discard-locals");
    trace_link_command(&cmd);
    match cmd.status() {
        Ok(s) if s.success() => {
            set_executable(out_path).map_err(NativeBuildError::Io)?;
            Ok(())
        }
        Ok(s) => Err(NativeBuildError::LinkerFailed(format!(
            "{} exited with {s}",
            linker.display()
        ))),
        Err(err) => Err(NativeBuildError::LinkerMissing(format!(
            "{}: {err}",
            linker.display()
        ))),
    }
}

/// The Rust sysroot whose musl CRT and `rust-lld` the link uses: the one
/// `gos` was built with while it is still installed, since the runtime
/// archives were compiled against it; otherwise `rustc --print sysroot`,
/// resolved once per process. A `RUSTC` override names another toolchain,
/// so it is always asked.
fn rustc_sysroot() -> std::result::Result<PathBuf, NativeBuildError> {
    static SYSROOT: std::sync::OnceLock<std::result::Result<PathBuf, String>> =
        std::sync::OnceLock::new();
    SYSROOT
        .get_or_init(|| {
            if std::env::var_os("RUSTC").is_none()
                && let Some(built_with) = option_env!("GOSSAMER_RUST_SYSROOT")
                && Path::new(built_with).is_dir()
            {
                return Ok(PathBuf::from(built_with));
            }
            let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
            let out = std::process::Command::new(&rustc)
                .args(["--print", "sysroot"])
                .output()
                .map_err(|err| format!("rustc --print sysroot: {err}"))?;
            if !out.status.success() {
                return Err(format!("rustc --print sysroot exited with {}", out.status));
            }
            Ok(PathBuf::from(
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
            ))
        })
        .clone()
        .map_err(NativeBuildError::LinkerMissing)
}

/// Windows MSVC link path - invokes `rust-lld -flavor link` with
/// MSVC-style flags. `cc` on Windows runners typically resolves to
/// MinGW gcc, which can't link MSVC-ABI rlibs (the runtime is built
/// against `windows-msvc`). `rust-lld.exe` ships with every rustup
/// toolchain and speaks the MSVC link.exe interface, so we don't
/// need vcvars or a pre-installed Visual Studio link.exe in PATH.
#[cfg(windows)]
fn link_windows_msvc(
    object_paths: &[PathBuf],
    runtime_lib: &Path,
    extra_archives: &[PathBuf],
    libraries: &NativeLinks,
    out_path: &Path,
    order: Option<&Path>,
    opts: LinkOptions,
) -> std::result::Result<(), NativeBuildError> {
    use std::ffi::OsString;

    let linker = locate_rust_lld()?;
    let mut args: Vec<OsString> = vec!["/NOLOGO".into()];
    // Do not depend on lld-link's changing defaults. These are the COFF
    // equivalents of the release dead-strip path used on POSIX targets.
    args.extend(
        windows_link_optimisation_flags(opts)
            .iter()
            .map(OsString::from),
    );
    args.extend(
        windows_reproducible_link_flags(gossamer_codegen_llvm::reproducible_enabled())
            .into_iter()
            .map(OsString::from),
    );
    args.push(windows_stack_reserve_flag().into());
    args.extend(
        windows_subsystem_flags(opts.windows_subsystem)
            .into_iter()
            .map(OsString::from),
    );
    if let Some(order) = order {
        // The functions the order file names come first and together, as
        // on Linux and macOS; LNK4037 is a name the code no longer has.
        let mut order_arg = OsString::from("/ORDER:@");
        order_arg.push(order);
        args.push(order_arg);
        args.push("/IGNORE:4037".into());
    }
    let mut out_arg = OsString::from("/OUT:");
    out_arg.push(out_path);
    args.push(out_arg);
    args.extend(object_paths.iter().map(OsString::from));
    args.push(runtime_lib.into());
    args.extend(extra_archives.iter().map(OsString::from));
    if !extra_archives.is_empty() {
        // A `[rust-bindings]` archive linked beside the runtime's carries a
        // Rust standard library of its own, and the two define the same
        // unmangled std symbols. `/FORCE:MULTIPLE` is the MSVC linker's
        // equivalent of GNU ld's `--allow-multiple-definition`.
        args.push("/FORCE:MULTIPLE".into());
    }
    for dir in &libraries.search {
        args.push(format!("/LIBPATH:{}", dir.display()).into());
    }
    for library in &libraries.libraries {
        args.push(format!("{library}.lib").into());
    }
    args.extend(libraries.staticlib_args.iter().map(OsString::from));
    args.extend(MSVC_SYSTEM_LIBRARIES.iter().map(OsString::from));
    // Windows caps a command line at 32,767 characters, which a program's
    // object paths can pass, so the arguments go in a response file.
    let response = out_path.with_extension("link.rsp");
    let text = windows_response_file(&args).map_err(NativeBuildError::LinkerFailed)?;
    std::fs::write(&response, text).map_err(|e| {
        NativeBuildError::LinkerFailed(format!("writing {}: {e}", response.display()))
    })?;
    let mut response_arg = OsString::from("@");
    response_arg.push(&response);
    let mut cmd = std::process::Command::new(&linker);
    cmd.arg("-flavor").arg("link").arg(response_arg);
    if std::env::var_os("GOS_LINK_VERBOSE").is_some() {
        eprintln!(
            "gos build: link: {} -flavor link {}",
            linker.display(),
            render_args(&args)
        );
    }
    let status = cmd.status();
    let _ = std::fs::remove_file(&response);
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(NativeBuildError::LinkerFailed(format!(
            "{} exited with {s}",
            linker.display()
        ))),
        Err(err) => Err(NativeBuildError::LinkerMissing(format!(
            "{}: {err}",
            linker.display()
        ))),
    }
}

/// The text of a response file holding `args`, one per line, each quoted
/// as the Windows command line quotes it (the tokenizer lld-link reads
/// response files with): backslashes are literal except before a quote,
/// where they are doubled, and a quote is escaped with a backslash.
#[cfg(any(windows, test))]
fn windows_response_file(args: &[std::ffi::OsString]) -> Result<String, String> {
    let mut out = String::new();
    for arg in args {
        let text = arg
            .to_str()
            .ok_or_else(|| format!("link argument {} is not valid Unicode", arg.display()))?;
        out.push('"');
        let mut backslashes = 0;
        for c in text.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    out.extend(std::iter::repeat_n('\\', backslashes));
                    out.push(c);
                    backslashes = 0;
                }
            }
        }
        // Backslashes before the closing quote would escape it.
        out.extend(std::iter::repeat_n('\\', backslashes * 2));
        out.push_str("\"\n");
    }
    Ok(out)
}

/// `args` as one line, for `GOS_LINK_VERBOSE`.
#[cfg(windows)]
fn render_args(args: &[std::ffi::OsString]) -> String {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The Windows import libraries the runtime's objects call into.
const MSVC_SYSTEM_LIBRARIES: [&str; 12] = [
    "advapi32.lib",
    "bcrypt.lib",
    "kernel32.lib",
    "ntdll.lib",
    "userenv.lib",
    "ws2_32.lib",
    "synchronization.lib",
    "dbghelp.lib",
    "msvcrt.lib",
    "ucrt.lib",
    "vcruntime.lib",
    "legacy_stdio_definitions.lib",
];

#[cfg(not(windows))]
fn link_windows_msvc(
    _object_paths: &[PathBuf],
    _runtime_lib: &Path,
    _extra_archives: &[PathBuf],
    _libraries: &NativeLinks,
    _out_path: &Path,
    _order: Option<&Path>,
    _opts: LinkOptions,
) -> std::result::Result<(), NativeBuildError> {
    Err(NativeBuildError::LinkerMissing(
        "Windows MSVC link path is only available on a Windows host".to_string(),
    ))
}

/// Finds `rust-lld.exe` inside the active rustup toolchain. Asks
/// `rustc --print sysroot` rather than guessing the toolchain path.
#[cfg(windows)]
fn locate_rust_lld() -> std::result::Result<PathBuf, NativeBuildError> {
    let candidate = rustc_sysroot()?
        .join("lib")
        .join("rustlib")
        .join("x86_64-pc-windows-msvc")
        .join("bin")
        .join("rust-lld.exe");
    if candidate.exists() {
        return Ok(candidate);
    }
    Ok(PathBuf::from("rust-lld.exe"))
}

/// Lowers the checked frontend into one or two object files under `tmp_dir`,
/// picking the codegen tier from `release`. Returns the object
/// paths plus the recorded target triple for the linker step.
fn emit_native_objects(
    unit_name: &str,
    tmp_dir: &Path,
    release: bool,
    static_musl: bool,
    checked: gossamer_driver::CheckedFrontend,
    timings: &mut BuildTimings,
) -> std::result::Result<(Vec<PathBuf>, Option<String>), NativeBuildError> {
    // LLVM is the canonical native backend. Strict lowering is
    // default-on so any backend lowering bug is a hard top-level
    // error. `gos build --release` re-asserts that default
    // explicitly here so callers cannot accidentally get a mixed
    // native binary.
    gossamer_codegen_llvm::set_strict_lowering(true);
    gossamer_codegen_llvm::set_opt_profile(if release {
        gossamer_codegen_llvm::OptProfile::Release
    } else {
        gossamer_codegen_llvm::OptProfile::Debug
    });
    gossamer_codegen_llvm::set_static_musl_link(static_musl);
    // The object cache is the user's, shared by every project: an object is
    // keyed by the exact IR it was compiled from, so a dependency's modules
    // compiled for one program serve every other program using them.
    let llvm_obj_dir = tmp_dir.join("llvm");
    fs::create_dir_all(&llvm_obj_dir)
        .map_err(|e| NativeBuildError::Io(anyhow!("creating {}: {e}", llvm_obj_dir.display())))?;
    let cl_path = tmp_dir.join(format!("{unit_name}.cl.o"));
    let build =
        gossamer_driver::compile_at_paths_from_frontend(checked, &llvm_obj_dir, &cl_path, release)
            .map_err(|err| NativeBuildError::BackendFailed(format!("{err:#}")))?;
    timings.body_count = build.body_count;
    timings.pruned_count = build.pruned_count;
    timings.llvm_object_count = build.llvm_object_count;
    timings.cranelift_companion = build.has_cranelift_companion;
    timings.mir = build.mir_phases;
    let _ = cl_path;
    Ok((build.llvm_objects, Some(build.triple)))
}

// The `Result` is load-bearing on unix (the `chmod` below can fail); on
// non-unix the body is infallible, which is the only configuration where
// clippy sees an always-`Ok` return.
#[allow(clippy::unnecessary_wraps)]
fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        use anyhow::Context;

        use crate::paths::friendly_io_error;

        let meta = fs::metadata(path).map_err(|e| friendly_io_error(e, path))?;
        let mut perms = meta.permissions();
        perms.set_mode(perms.mode() | 0o111);
        fs::set_permissions(path, perms).with_context(|| format!("chmod +x {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_windows_response_file_quotes_each_argument_once() {
        use std::ffi::OsString;
        let args: Vec<OsString> = [
            r"/OUT:C:\Users\runner admin\Temp\app.exe",
            r"C:\objs\a.o",
            r#"/DEFAULTLIB:say "hi""#,
            r"C:\trailing\",
            r#"back\"quote"#,
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let text = super::windows_response_file(&args).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                r#""/OUT:C:\Users\runner admin\Temp\app.exe""#,
                r#""C:\objs\a.o""#,
                r#""/DEFAULTLIB:say \"hi\"""#,
                r#""C:\trailing\\""#,
                r#""back\\\"quote""#,
            ]
        );
    }

    #[test]
    fn a_framework_links_with_its_flag_on_macos_only() {
        let target = |os| super::LinkTarget {
            triple: String::new(),
            os,
            arch: "aarch64",
            env: super::Env::None,
            is_cross: false,
        };
        let links = super::NativeLinks {
            libraries: Vec::new(),
            frameworks: vec!["Cocoa".to_string(), "Metal".to_string()],
            search: Vec::new(),
            staticlib_args: Vec::new(),
        };
        assert_eq!(
            super::framework_args(&target(super::Os::MacOs), &links).ok(),
            Some(vec![
                "-framework".to_string(),
                "Cocoa".to_string(),
                "-framework".to_string(),
                "Metal".to_string(),
            ])
        );
        assert!(super::framework_args(&target(super::Os::Linux), &links).is_err());
    }

    #[test]
    fn a_link_naming_libraries_keeps_the_platform_linker_search() {
        let runtime_only = super::NativeLinks {
            libraries: Vec::new(),
            frameworks: Vec::new(),
            search: Vec::new(),
            staticlib_args: Vec::new(),
        };
        assert!(super::mold_resolves_like_the_platform_linker(&runtime_only));
        let named = super::NativeLinks {
            libraries: vec!["SDL3".to_string()],
            frameworks: Vec::new(),
            search: Vec::new(),
            staticlib_args: Vec::new(),
        };
        assert!(!super::mold_resolves_like_the_platform_linker(&named));
    }

    #[test]
    fn packed_relative_relocations_need_glibc_2_36() {
        assert!(super::glibc_version_reads_relr("2.36"));
        assert!(super::glibc_version_reads_relr("2.39"));
        assert!(super::glibc_version_reads_relr("3.0"));
        assert!(!super::glibc_version_reads_relr("2.35"));
        assert!(!super::glibc_version_reads_relr("2.9"));
        assert!(!super::glibc_version_reads_relr("musl"));
    }

    #[test]
    fn a_static_musl_build_names_the_musl_triple() {
        assert_eq!(
            super::linked_triple("x86_64-unknown-linux-gnu", true),
            "x86_64-unknown-linux-musl"
        );
        assert_eq!(
            super::linked_triple("x86_64-unknown-linux-gnu", false),
            "x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            super::linked_triple("aarch64-apple-darwin", true),
            "aarch64-apple-darwin"
        );
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "gossamer-build-test-{}-{id}-{name}",
            std::process::id()
        ))
    }

    #[test]
    fn pgo_profile_staleness_uses_strict_timestamp_ordering() {
        let older = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        let newer = std::time::UNIX_EPOCH + std::time::Duration::from_secs(2);
        assert!(super::pgo_profile_is_stale(older, newer));
        assert!(!super::pgo_profile_is_stale(newer, older));
        assert!(!super::pgo_profile_is_stale(older, older));
    }

    #[test]
    fn only_ld_prime_reads_as_taking_an_optimisation_level() {
        let xcode15 = "@(#)PROGRAM:ld PROJECT:ld-1015.7\nBUILD 18:48:48 Aug 22 2023\n\
                       configured to support archs: armv6 armv7 arm64 x86_64";
        let xcode14 = "@(#)PROGRAM:ld  PROJECT:ld64-820.1\nBUILD 20:07:01 Nov  7 2022\n\
                       configured to support archs: armv6 armv7 arm64 x86_64";
        assert_eq!(
            super::AppleLinker::from_version(xcode15),
            super::AppleLinker::Prime
        );
        assert_eq!(
            super::AppleLinker::from_version(xcode14),
            super::AppleLinker::Other
        );
        assert_eq!(
            super::AppleLinker::from_version("GNU ld 2.42"),
            super::AppleLinker::Other
        );
        assert_eq!(
            super::AppleLinker::from_version(""),
            super::AppleLinker::Other
        );
    }

    #[test]
    fn the_host_link_driver_prefers_gos_cc_then_cc() {
        let named = |s: &str| Some(s.to_string());
        assert_eq!(
            super::c_driver_from(named("clang-18"), named("gcc")),
            "clang-18"
        );
        assert_eq!(super::c_driver_from(None, named("gcc")), "gcc");
        assert_eq!(super::c_driver_from(named(""), named("gcc")), "gcc");
        assert_eq!(super::c_driver_from(None, None), "cc");
    }

    #[test]
    fn render_command_joins_program_and_args() {
        let mut cmd = std::process::Command::new("cc");
        cmd.arg("a.o").arg("-o").arg("out").arg("-lpthread");
        assert_eq!(super::render_command(&cmd), "cc a.o -o out -lpthread");
    }

    #[test]
    fn macos_link_command_uses_supported_deployment_target() {
        let mut cmd = std::process::Command::new("cc");
        super::configure_macos_link_command_with_target(
            &mut cmd,
            gossamer_driver::macos_deployment::DEFAULT_MACOSX_DEPLOYMENT_TARGET,
        );

        let flag = format!(
            "-mmacosx-version-min={}",
            gossamer_driver::macos_deployment::DEFAULT_MACOSX_DEPLOYMENT_TARGET
        );
        assert!(
            cmd.get_args().any(|arg| arg == std::ffi::OsStr::new(&flag)),
            "link command missing the default deployment flag: {}",
            super::render_command(&cmd)
        );
        let deployment_target = cmd
            .get_envs()
            .find(|(name, _)| {
                *name == gossamer_driver::macos_deployment::MACOSX_DEPLOYMENT_TARGET_ENV
            })
            .and_then(|(_, value)| value)
            .expect("link command deployment target environment");
        assert_eq!(
            deployment_target,
            gossamer_driver::macos_deployment::DEFAULT_MACOSX_DEPLOYMENT_TARGET
        );
    }

    #[test]
    fn musl_triple_for_arch_selects_by_arch() {
        assert_eq!(
            super::musl_triple_for_arch("aarch64"),
            "aarch64-unknown-linux-musl"
        );
        assert_eq!(
            super::musl_triple_for_arch("x86_64"),
            "x86_64-unknown-linux-musl"
        );
    }

    #[test]
    fn cross_link_target_decodes_aarch64_musl() {
        let lt = super::resolve_link_target(Some("aarch64-unknown-linux-musl"));
        assert_eq!(lt.arch, "aarch64");
        assert!(matches!(lt.os, super::Os::Linux));
        assert!(matches!(lt.env, super::Env::Musl));
        // A non-host triple is always a cross build, on any host.
        assert!(lt.is_cross);
    }

    #[test]
    fn cross_link_target_decodes_x86_64_musl() {
        let lt = super::resolve_link_target(Some("x86_64-unknown-linux-musl"));
        assert_eq!(lt.arch, "x86_64");
        assert!(matches!(lt.os, super::Os::Linux));
        assert!(matches!(lt.env, super::Env::Musl));
    }

    #[test]
    fn host_link_target_is_not_cross() {
        let lt = super::resolve_link_target(None);
        assert!(!lt.is_cross);
        match std::env::consts::ARCH {
            "x86_64" => assert_eq!(lt.arch, "x86_64"),
            "aarch64" => assert_eq!(lt.arch, "aarch64"),
            _ => {}
        }
    }

    #[test]
    fn the_runtime_built_with_the_cli_outranks_another_tree_under_the_working_directory() {
        let root = scratch("runtime-lookup");
        let triple = super::musl_triple_for_arch(std::env::consts::ARCH);
        let decoy = root.join("project/target").join(triple).join("release");
        let own = root.join("cli-tree/libgossamer_runtime.a");
        std::fs::create_dir_all(&decoy).expect("create the decoy tree");
        std::fs::create_dir_all(own.parent().expect("a parent")).expect("create the cli tree");
        std::fs::write(decoy.join("libgossamer_runtime.a"), b"decoy").expect("write the decoy");
        std::fs::write(&own, b"own").expect("write the cli's runtime");
        let Ok(found) =
            super::runtime_lib_for_target(triple, None, own.to_str(), &root.join("project"))
        else {
            panic!("no runtime archive found");
        };
        assert_eq!(found, own);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cross_runtime_lookup_errors_when_absent() {
        // A bogus triple with no archive must error, never silently
        // return the host (x86) archive for a foreign-arch link.
        let r = super::find_runtime_lib_for_target("aarch64-unknown-linux-gnu-bogus-nonexistent");
        assert!(r.is_err());
    }

    #[test]
    fn linked_artifact_stamp_hits_and_invalidates_with_output() {
        let root = scratch("stamp");
        std::fs::create_dir_all(&root).expect("create scratch");
        let output = root.join("app");
        let stamp = root.join("app.stamp");
        std::fs::write(&output, b"binary").expect("write output");
        let outcome = super::NativeBuildOutcome {
            native_inputs: Vec::new(),
            size: 6,
            note: "test link".to_string(),
        };
        super::store_successful_build(&stamp, &output, "key-a", &outcome, &[]);
        let hit = super::load_unchanged_build(&stamp, &output, "key-a").expect("stamp hit");
        assert_eq!(hit.size, 6);
        assert!(hit.note.contains("unchanged"));
        assert!(super::load_unchanged_build(&stamp, &output, "key-b").is_none());

        std::fs::write(&output, b"changed binary").expect("replace output");
        assert!(
            super::load_unchanged_build(&stamp, &output, "key-a").is_none(),
            "an externally replaced artifact must not be accepted"
        );
        std::fs::remove_dir_all(root).expect("remove scratch");
    }

    /// A file a `comptime` region read is an input of the build even
    /// though no line of the source names it, so editing one has to
    /// invalidate the artifact the fold's result was compiled into.
    #[test]
    fn a_stamp_invalidates_when_a_comptime_input_changes() {
        let root = scratch("stamp-comptime-input");
        std::fs::create_dir_all(&root).expect("create scratch");
        let output = root.join("app");
        let stamp = root.join("app.stamp");
        let embedded = root.join("profile.toml");
        std::fs::write(&output, b"binary").expect("write output");
        std::fs::write(&embedded, b"level = \"standard\"\n").expect("write embedded asset");
        let outcome = super::NativeBuildOutcome {
            native_inputs: Vec::new(),
            size: 6,
            note: "test link".to_string(),
        };
        let inputs = vec![embedded.clone()];
        super::store_successful_build(&stamp, &output, "key-a", &outcome, &inputs);
        assert!(
            super::load_unchanged_build(&stamp, &output, "key-a").is_some(),
            "an untouched input is still a hit"
        );

        std::fs::write(&embedded, b"level = \"strict\"\n").expect("edit embedded asset");
        assert!(
            super::load_unchanged_build(&stamp, &output, "key-a").is_none(),
            "an edited comptime input must not be accepted"
        );

        super::store_successful_build(&stamp, &output, "key-a", &outcome, &inputs);
        std::fs::remove_file(&embedded).expect("remove embedded asset");
        assert!(
            super::load_unchanged_build(&stamp, &output, "key-a").is_none(),
            "a removed comptime input must not be accepted"
        );
        std::fs::remove_dir_all(root).expect("remove scratch");
    }

    /// A path that appears only after the build is an input too: a
    /// `comptime` region that asked whether it existed compiled the
    /// answer in.
    #[test]
    fn a_stamp_invalidates_when_a_comptime_input_appears() {
        let root = scratch("stamp-comptime-appears");
        std::fs::create_dir_all(&root).expect("create scratch");
        let output = root.join("app");
        let stamp = root.join("app.stamp");
        let absent = root.join("override.toml");
        std::fs::write(&output, b"binary").expect("write output");
        let outcome = super::NativeBuildOutcome {
            native_inputs: Vec::new(),
            size: 6,
            note: "test link".to_string(),
        };
        super::store_successful_build(
            &stamp,
            &output,
            "key-a",
            &outcome,
            std::slice::from_ref(&absent),
        );
        assert!(super::load_unchanged_build(&stamp, &output, "key-a").is_some());
        std::fs::write(&absent, b"level = \"none\"\n").expect("create the absent input");
        assert!(
            super::load_unchanged_build(&stamp, &output, "key-a").is_none(),
            "a comptime input that came into existence must not be accepted"
        );
        std::fs::remove_dir_all(root).expect("remove scratch");
    }

    #[test]
    fn linked_artifact_key_changes_with_the_rust_sources_of_its_bindings() {
        let root = scratch("binding-key");
        let core = root.join("core");
        let binding = root.join("binding");
        for dir in [root.join("src"), core.join("src"), binding.join("src")] {
            std::fs::create_dir_all(dir).expect("create scratch");
        }
        std::fs::write(
            root.join("project.toml"),
            "[project]\nid = \"example.com/app\"\nversion = \"0.1.0\"\n\n\
             [rust-bindings]\nprobe-binding = { path = \"binding\" }\n",
        )
        .expect("write manifest");
        let entry = root.join("src/main.gos");
        std::fs::write(&entry, b"fn main() {}\n").expect("write entry");
        std::fs::write(
            binding.join("Cargo.toml"),
            "[package]\nname = \"probe-binding\"\nversion = \"0.1.0\"\n\n\
             [dependencies]\ncore = { path = \"../core\" }\n",
        )
        .expect("write binding manifest");
        std::fs::write(binding.join("src/lib.rs"), "pub fn f() {}\n").expect("write binding");
        std::fs::write(core.join("Cargo.toml"), "[package]\nname = \"core\"\n")
            .expect("write core manifest");
        let core_source = core.join("src/lib.rs");
        std::fs::write(&core_source, "pub fn g() {}\n").expect("write core");
        let output = root.join("app");
        let options = super::LinkOptions {
            release: false,
            debug_info: false,
            runtime: super::RuntimeBuild::Shipped,
            dynamic: true,
            windows_subsystem: super::WindowsSubsystem::Console,
            report: super::ArtifactReport::Summary,
        };
        let key =
            || super::build_artifact_key(&entry, "fn main() {}\n", None, options, &output).unwrap();
        let before = key();
        assert_eq!(before, key());
        // A crate the binding names by path is part of what the build links.
        std::fs::write(&core_source, "pub fn g() { let _ = 1; }\n").expect("edit core");
        assert_ne!(before, key());
        std::fs::remove_dir_all(root).expect("remove scratch");
    }

    #[test]
    fn linked_artifact_key_changes_with_source_and_profile() {
        let root = scratch("key");
        std::fs::create_dir_all(&root).expect("create scratch");
        let entry = root.join("main.gos");
        let output = root.join("app");
        std::fs::write(&entry, b"fn main() {}\n").expect("write entry");
        let debug = super::LinkOptions {
            release: false,
            debug_info: false,
            runtime: super::RuntimeBuild::Shipped,
            dynamic: true,
            windows_subsystem: super::WindowsSubsystem::Console,
            report: super::ArtifactReport::Summary,
        };
        let release = super::LinkOptions {
            release: true,
            debug_info: false,
            runtime: super::RuntimeBuild::Shipped,
            dynamic: true,
            windows_subsystem: super::WindowsSubsystem::Console,
            report: super::ArtifactReport::Summary,
        };
        let first =
            super::build_artifact_key(&entry, "fn main() {}\n", None, debug, &output).unwrap();
        let source_changed = super::build_artifact_key(
            &entry,
            "fn main() { println(\"changed\") }\n",
            None,
            debug,
            &output,
        )
        .unwrap();
        let profile_changed =
            super::build_artifact_key(&entry, "fn main() {}\n", None, release, &output).unwrap();
        assert_ne!(first, source_changed);
        assert_ne!(first, profile_changed);
        std::fs::remove_dir_all(root).expect("remove scratch");
    }

    #[test]
    fn linked_artifact_key_changes_with_frame_pointers_from_the_flag_or_the_project() {
        let root = scratch("key-frame-pointers");
        std::fs::create_dir_all(&root).expect("create scratch");
        let entry = root.join("main.gos");
        let output = root.join("app");
        std::fs::write(&entry, b"fn main() {}\n").expect("write entry");
        let options = |frame_pointers: bool| super::LinkOptions {
            release: true,
            debug_info: false,
            runtime: if frame_pointers {
                super::RuntimeBuild::FramePointers
            } else {
                super::RuntimeBuild::Shipped
            },
            dynamic: true,
            windows_subsystem: super::WindowsSubsystem::Console,
            report: super::ArtifactReport::Summary,
        };
        let key = |opts| {
            super::build_artifact_key(&entry, "fn main() {}\n", None, opts, &output).unwrap()
        };
        let plain = key(options(false));
        let flagged = key(options(true));
        assert_ne!(plain, flagged);
        assert!(!super::wants_frame_pointers(&entry, options(false)));
        assert!(super::wants_frame_pointers(&entry, options(true)));

        let manifest = "[project]\nid = \"example.com/app\"\nversion = \"0.1.0\"\n";
        std::fs::write(root.join("project.toml"), manifest).expect("write manifest");
        assert!(!super::wants_frame_pointers(&entry, options(false)));
        std::fs::write(
            root.join("project.toml"),
            format!("{manifest}frame-pointers = true\n"),
        )
        .expect("write manifest");
        assert!(super::wants_frame_pointers(&entry, options(false)));
        assert_eq!(key(options(false)), key(options(true)));
        std::fs::remove_dir_all(root).expect("remove scratch");
    }

    #[test]
    fn target_link_plans_are_explicit_for_both_profiles() {
        let debug = super::LinkOptions {
            release: false,
            debug_info: false,
            runtime: super::RuntimeBuild::Shipped,
            dynamic: true,
            windows_subsystem: super::WindowsSubsystem::Console,
            report: super::ArtifactReport::Summary,
        };
        let release = super::LinkOptions {
            release: true,
            debug_info: false,
            runtime: super::RuntimeBuild::Shipped,
            dynamic: true,
            windows_subsystem: super::WindowsSubsystem::Console,
            report: super::ArtifactReport::Summary,
        };
        let prime = super::AppleLinker::Prime;
        assert_eq!(
            super::macos_link_optimisation_flag(debug, prime),
            Some("-Wl,-O0")
        );
        assert_eq!(
            super::macos_link_optimisation_flag(release, prime),
            Some("-Wl,-O1")
        );
        let classic = super::AppleLinker::Other;
        assert_eq!(super::macos_link_optimisation_flag(debug, classic), None);
        assert_eq!(super::macos_link_optimisation_flag(release, classic), None);
        assert_eq!(
            super::windows_link_optimisation_flags(debug),
            ["/OPT:NOREF", "/OPT:NOICF"]
        );
        assert_eq!(
            super::windows_link_optimisation_flags(release),
            ["/OPT:REF", "/OPT:ICF", "/INCREMENTAL:NO"]
        );
    }

    #[test]
    fn a_reproducible_windows_link_replaces_the_pe_timestamp() {
        assert_eq!(super::windows_reproducible_link_flags(true), ["/Brepro"]);
        assert!(super::windows_reproducible_link_flags(false).is_empty());
        assert_eq!(
            super::mingw_reproducible_link_flags(true),
            ["-Wl,--no-insert-timestamp"]
        );
        assert!(super::mingw_reproducible_link_flags(false).is_empty());
    }

    #[test]
    fn a_windowed_program_keeps_main_as_its_entry() {
        use gossamer_pkg::manifest::WindowsSubsystem;
        assert_eq!(
            super::windows_subsystem_flags(WindowsSubsystem::Console),
            ["/SUBSYSTEM:CONSOLE"]
        );
        assert_eq!(
            super::windows_subsystem_flags(WindowsSubsystem::Windows),
            ["/SUBSYSTEM:WINDOWS", "/ENTRY:mainCRTStartup"]
        );
        assert!(super::mingw_subsystem_flags(WindowsSubsystem::Console).is_empty());
        assert_eq!(
            super::mingw_subsystem_flags(WindowsSubsystem::Windows),
            ["-Wl,--subsystem,windows"]
        );
    }

    #[test]
    fn a_windows_link_reserves_the_main_thread_stack() {
        assert_eq!(super::windows_stack_reserve_flag(), "/STACK:16777216");
        assert_eq!(super::mingw_stack_reserve_flag(), "-Wl,--stack,16777216");
    }
}
