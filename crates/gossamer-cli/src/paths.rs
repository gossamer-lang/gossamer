//! Path-resolution + filesystem helpers shared by every subcommand.
//!
//! Centralising these here keeps `main.rs` minimal and gives every
//! subcommand the same project-root / source-discovery behaviour.

use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow};
use gossamer_pkg::{Manifest, find_manifest};

/// `true` when ANSI colour escapes should be written to stderr.
/// Honours `NO_COLOR` and `CLICOLOR=0`; otherwise tests for a TTY.
pub(crate) fn stderr_supports_colour() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if matches!(std::env::var("CLICOLOR").as_deref(), Ok("0")) {
        return false;
    }
    colour_forced() || std::io::stderr().is_terminal()
}

/// Whether `CLICOLOR_FORCE` asks for colour on a stream that is not a
/// terminal, as a command whose output another `gos` relays has.
pub(crate) fn colour_forced() -> bool {
    std::env::var("CLICOLOR_FORCE").is_ok_and(|value| !value.is_empty() && value != "0")
}

/// Reads `file` (after `.gos`-resolution) into a `String`. Wraps
/// the OS error in [`friendly_io_error`] so the diagnostic stream
/// stays free of libc artefacts.
pub(crate) fn read_source(file: &Path) -> Result<String> {
    let resolved = resolve_gos_source(file);
    fs::read_to_string(&resolved).map_err(|err| friendly_io_error(err, &resolved))
}

/// An entry's assembled compilation unit, plus the provenance needed to
/// report a diagnostic against the file its bytes were written in rather
/// than the assembled unit they were checked in.
pub(crate) struct EntryUnit {
    pub(crate) source: String,
    /// The entry path the unit was assembled from, matching the
    /// `origin` of every span that came from the entry itself.
    pub(crate) entry: PathBuf,
    pub(crate) origins: Vec<gossamer_pkg::bundle::BundledSpan>,
}

/// Reads `file` and auto-bundles every sibling `*.gos` in the same
/// directory by wrapping each in `mod NAME { ... }` and appending
/// it to the entry source. Used by entry-point commands
/// (`gos`, `gos build`) so cross-module calls
/// (`other::greet()` in `main.gos` referencing
/// `src/other.gos::greet`) resolve at runtime. See
/// [`gossamer_pkg::bundle`] for the bundling contract. The unit keeps
/// each span's origin file.
pub(crate) fn read_entry_unit(file: &Path) -> Result<EntryUnit> {
    // A bare relative entry (`gos run main.gos`) has an empty
    // `parent()`; the module scan must read the entry's real
    // directory, so anchor the path to the cwd first.
    let resolved =
        std::path::absolute(resolve_gos_source(file)).unwrap_or_else(|_| resolve_gos_source(file));
    let entry = fs::read_to_string(&resolved).map_err(|err| friendly_io_error(err, &resolved))?;
    install_features(&resolved)?;
    require_prepared_dependencies(&resolved)?;
    let (source, origins) = gossamer_pkg::bundle::bundle_entry_source_traced(&resolved, entry);
    Ok(EntryUnit {
        source,
        entry: resolved,
        origins,
    })
}

/// Refuses a program whose declared dependencies are not all on disk,
/// naming each and how to get it, rather than letting its imports fail as
/// modules that do not exist.
pub(crate) fn require_prepared_dependencies(entry: &Path) -> Result<()> {
    use gossamer_pkg::bundle::Unprepared;
    let missing = gossamer_pkg::bundle::unprepared_dependencies(entry);
    if missing.is_empty() {
        return require_accepted_dependencies(entry);
    }
    let lines: Vec<String> = missing
        .iter()
        .map(|gap| match gap {
            Unprepared::Unfetched(id) => format!("  {id} is not fetched"),
            Unprepared::Drifted(id) => {
                format!(
                    "  {id} is pinned in project.lock to another source than project.toml declares"
                )
            }
            Unprepared::MissingPath(dir) => {
                format!(
                    "  the path dependency {} holds no project.toml",
                    dir.display()
                )
            }
        })
        .collect();
    let fetch = if missing
        .iter()
        .any(|gap| matches!(gap, Unprepared::Drifted(_)))
    {
        "\nrun `gos fetch --update` in the project to fetch them and update project.lock"
    } else if missing
        .iter()
        .any(|gap| matches!(gap, Unprepared::Unfetched(_)))
    {
        "\nrun `gos fetch` in the project to fetch them"
    } else {
        ""
    };
    Err(anyhow!(
        "dependencies are missing:\n{}{fetch}",
        lines.join("\n")
    ))
}

/// Refuses a program with a dependency whose own `project.toml` this
/// toolchain refuses (a `gossamer-version` it does not meet, a key it does
/// not know), naming the dependency and the reason, before anything compiles.
fn require_accepted_dependencies(entry: &Path) -> Result<()> {
    let refused = gossamer_pkg::bundle::refused_dependencies(entry);
    if refused.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = refused
        .iter()
        .map(|dependency| {
            format!(
                "  {} ({}): {}",
                dependency.name,
                dependency.manifest.display(),
                dependency.reason
            )
        })
        .collect();
    Err(anyhow!(
        "a dependency cannot be used with this toolchain:\n{}",
        lines.join("\n")
    ))
}

static FEATURE_REQUEST: parking_lot::Mutex<Option<gossamer_pkg::features::FeatureRequest>> =
    parking_lot::Mutex::new(None);

/// Records the features the command line asks for.
pub(crate) fn set_feature_request(request: gossamer_pkg::features::FeatureRequest) {
    *FEATURE_REQUEST.lock() = Some(request);
}

/// The features the command line asks for.
pub(crate) fn feature_request() -> gossamer_pkg::features::FeatureRequest {
    FEATURE_REQUEST.lock().clone().unwrap_or_default()
}

/// Hands a child `gos` the feature selection and `--comptime-io` level this
/// command line was given, so the child compiles the same program. Call it
/// before the child's subcommand is added.
pub(crate) fn forward_program_flags(command: &mut std::process::Command) {
    let request = feature_request();
    if !request.features.is_empty() {
        command.arg("--features").arg(request.features.join(","));
    }
    if request.no_default {
        command.arg("--no-default-features");
    }
    if let Some(level) = crate::comptime_fold::command_line_flag() {
        command.arg("--comptime-io").arg(level);
    }
}

/// Resolves the features of `entry`'s program from the command line's
/// request and installs them for the bundler (which optional dependencies
/// it includes) and for `#[cfg(feature = "..")]`.
pub(crate) fn install_features(entry: &Path) -> Result<()> {
    let request = FEATURE_REQUEST.lock().clone().unwrap_or_default();
    let resolved = match gossamer_pkg::features::resolve(entry, &request) {
        Ok(resolved) => resolved,
        Err(err) => {
            // A dependency whose source is not on disk is unknown to the
            // resolver, so a feature naming it fails; the missing source is
            // what to report.
            require_prepared_dependencies(entry)?;
            return Err(anyhow!("features: {err}"));
        }
    };
    gossamer_pkg::features::install(&resolved);
    gossamer_ast::cfg::set_package_features(resolved.per_package);
    install_embedded_zones(entry);
    Ok(())
}

/// Sets which IANA zones `entry`'s program embeds from its project's
/// `tzdata`; a file outside any project embeds the zones it names.
fn install_embedded_zones(entry: &Path) {
    use gossamer_parse::autoderive::{EmbeddedZones, set_embedded_zones};
    use gossamer_pkg::manifest::TzData;
    let tzdata = gossamer_pkg::manifest::find_manifest(entry)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| gossamer_pkg::manifest::Manifest::parse(&text).ok())
        .map_or(TzData::Named, |manifest| manifest.project.tzdata);
    set_embedded_zones(match tzdata {
        TzData::Named => EmbeddedZones::Named,
        TzData::All => EmbeddedZones::All,
        TzData::None => EmbeddedZones::None,
    });
}

/// Registers every file `unit` was assembled from and records which of
/// its regions came from which, so a diagnostic raised against the unit
/// resolves to the file the user wrote. Regions from the entry itself
/// already carry the right name and stay pointed at `unit`, unless the
/// comptime fold rewrote it.
pub(crate) fn register_unit_origins(
    map: &mut gossamer_lex::SourceMap,
    unit: gossamer_lex::FileId,
    entry: &Path,
    spans: &[gossamer_pkg::bundle::BundledSpan],
) {
    if spans.iter().all(|span| span.origin == entry) {
        return;
    }
    let generated = Path::new(gossamer_lex::GENERATED_FILE);
    // A unit the comptime fold rewrote no longer holds the entry's text at
    // the entry's offsets, so its regions resolve through the entry file.
    let folded = spans.iter().any(|span| span.origin == generated);
    let mut ids: Vec<(PathBuf, gossamer_lex::FileId)> = if folded {
        Vec::new()
    } else {
        vec![(entry.to_path_buf(), unit)]
    };
    let mut origins = Vec::with_capacity(spans.len());
    for span in spans {
        if span.origin == generated {
            // A splice's text is its own file, so a position in it resolves
            // to a line of what the fold wrote.
            let text = map
                .source(unit)
                .get(span.start as usize..span.end as usize)
                .unwrap_or_default()
                .to_string();
            let id = map.add_file(gossamer_lex::GENERATED_FILE, text);
            origins.push(gossamer_lex::OriginSpan {
                start: span.start,
                end: span.end,
                origin: id,
                origin_start: 0,
            });
            continue;
        }
        let known = ids
            .iter()
            .find(|(path, _)| *path == span.origin)
            .map(|(_, id)| *id);
        let id = if let Some(id) = known {
            id
        } else {
            let Ok(text) = fs::read_to_string(&span.origin) else {
                continue;
            };
            let id = map.add_file(span.origin.to_string_lossy().into_owned(), text);
            ids.push((span.origin.clone(), id));
            id
        };
        origins.push(gossamer_lex::OriginSpan {
            start: span.start,
            end: span.end,
            origin: id,
            origin_start: span.origin_start,
        });
    }
    map.set_origins(unit, origins);
}

/// Records the trailing `generated_len` bytes of `unit` - the code autoderive
/// appends after the program - as a file of their own.
///
/// A position in that code then resolves to a line within it, so a generated
/// method keeps its position, and a debug build its cached object, whatever
/// edits change the length of the files assembled before it.
pub(crate) fn register_generated_tail(
    map: &mut gossamer_lex::SourceMap,
    unit: gossamer_lex::FileId,
    generated_len: usize,
) {
    let source = map.source(unit);
    let Some(start) = source.len().checked_sub(generated_len) else {
        return;
    };
    if generated_len == 0 || !source.is_char_boundary(start) {
        return;
    }
    let (Ok(start), Ok(end)) = (u32::try_from(start), u32::try_from(source.len())) else {
        return;
    };
    let tail = source[start as usize..].to_string();
    let generated = map.add_file(gossamer_driver::GENERATED_FILE, tail);
    map.add_origin(
        unit,
        gossamer_lex::OriginSpan {
            start,
            end,
            origin: generated,
            origin_start: 0,
        },
    );
}

/// Renders a `std::io::Error` as a clean diagnostic free of
/// libc artefacts (`(os error N)` tails, `stat`/`reading`
/// syscall prefixes). Path-aware where a path is available.
pub(crate) fn friendly_io_error(err: std::io::Error, path: &Path) -> anyhow::Error {
    use std::io::ErrorKind;
    let display = path.display();
    let msg = match err.kind() {
        ErrorKind::NotFound => format!("file not found: {display}"),
        ErrorKind::PermissionDenied => format!("permission denied: {display}"),
        ErrorKind::IsADirectory => format!("expected a file, found a directory: {display}"),
        ErrorKind::NotADirectory => format!("expected a directory, found a file: {display}"),
        ErrorKind::AlreadyExists => format!("already exists: {display}"),
        ErrorKind::InvalidData => format!("invalid file contents: {display}"),
        ErrorKind::TimedOut => format!("timed out reading {display}"),
        ErrorKind::WriteZero => format!("could not write to {display}"),
        // Other (genuinely surprising) errors keep the kind name
        // so the user has something to grep for, but still drop
        // the libc `(os error N)` tail that std prepends.
        kind => format!("{display}: {kind:?}"),
    };
    anyhow!(msg)
}

/// Resolves a source argument while preserving explicit user intent.
/// Existing files are read exactly as named, regardless of extension.
/// A missing extensionless path may still resolve to `path.gos` as a
/// convenience for `gos run foo`.
pub(crate) fn resolve_gos_source(path: &Path) -> PathBuf {
    if path.exists() {
        return path.to_path_buf();
    }
    if path.extension().is_none() {
        let with_ext = path.with_extension("gos");
        if with_ext.exists() {
            return with_ext;
        }
    }
    path.to_path_buf()
}

/// Current-project filesystem context discovered from the process cwd.
///
/// Commands often need the nearest `project.toml` more than once during a
/// single invocation (runner dispatch, source entry resolution, static binding
/// setup). This memoizes only the manifest lookup and parse; source files and
/// dependency bundles still read fresh from disk at their existing call sites.
#[derive(Debug, Clone)]
pub(crate) struct ProjectContext {
    pub(crate) cwd: PathBuf,
    pub(crate) manifest_path: Option<PathBuf>,
    manifest: Option<std::result::Result<Manifest, String>>,
}

impl ProjectContext {
    pub(crate) fn manifest_dir(&self) -> Option<PathBuf> {
        self.manifest_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    }

    pub(crate) fn manifest_result(&self) -> Option<std::result::Result<&Manifest, &str>> {
        self.manifest
            .as_ref()
            .map(|result| result.as_ref().map_err(String::as_str))
    }

    /// The manifest with the `[rust-bindings]` of every package the program
    /// depends on merged in: what `gos run` loads and a native build links.
    pub(crate) fn binding_manifest(&self) -> Option<std::result::Result<Manifest, &str>> {
        let dir = self.manifest_dir().unwrap_or_else(|| PathBuf::from("."));
        self.manifest_result().map(|result| {
            result.map(|manifest| gossamer_pkg::bundle::with_dependency_bindings(manifest, &dir))
        })
    }
}

fn load_project_context(start: &Path) -> ProjectContext {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let anchor = if start.is_absolute() {
        start.to_path_buf()
    } else {
        cwd.join(start)
    };
    let manifest_path = find_manifest(&anchor);
    let manifest = manifest_path.as_ref().and_then(|path| {
        let text = fs::read_to_string(path).ok()?;
        Some(Manifest::parse(&text).map_err(|err| format!("{}: {err}", path.display())))
    });
    ProjectContext {
        cwd,
        manifest_path,
        manifest,
    }
}

/// Returns the memoized current-project context, recomputing when cwd changes.
pub(crate) fn project_context() -> ProjectContext {
    static CACHE: Mutex<Option<ProjectContext>> = Mutex::new(None);

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut guard = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ctx) = guard.as_ref()
        && ctx.cwd == cwd
    {
        return ctx.clone();
    }

    let ctx = load_project_context(&cwd);
    *guard = Some(ctx.clone());
    ctx
}

/// Returns the project context containing `entry`, independent of the process
/// cwd. Explicit path builds/checks use this so project-local bindings follow
/// the source file the user named.
pub(crate) fn project_context_for_entry(entry: &Path) -> ProjectContext {
    load_project_context(entry)
}

/// Installs the foreign-function rule of the project `subject` (a source
/// file or a directory, the working directory when `None`) belongs to:
/// ungoverned outside a project, denied when its `project.toml` sets
/// `ffi = false` or does not parse, allowed otherwise.
pub(crate) fn install_foreign_policy(subject: Option<&Path>) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let subject = subject.map_or_else(|| cwd.clone(), |path| cwd.join(path));
    gossamer_driver::set_foreign_policy(gossamer_driver::ForeignPolicy::for_path(&subject));
}

/// The directories `links` names, each resolved against the root of the
/// package that declares it: the project `entry` belongs to, or one of its
/// path dependencies.
pub(crate) fn foreign_search_dirs(
    entry: &Path,
    links: &gossamer_driver::ForeignLinks,
) -> Vec<PathBuf> {
    if links.search.is_empty() {
        return Vec::new();
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let entry = cwd.join(entry);
    let project_root = gossamer_pkg::manifest::find_manifest(&entry)
        .and_then(|manifest| manifest.parent().map(Path::to_path_buf))
        .or_else(|| entry.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| cwd.clone());
    let dependencies = gossamer_pkg::bundle::path_dependency_roots(&entry);
    links
        .search
        .iter()
        .filter_map(|(dependency, dir)| {
            let root = match dependency {
                None => project_root.clone(),
                Some(id) => dependencies.iter().find(|(dep, _)| dep == id)?.1.clone(),
            };
            Some(root.join(dir))
        })
        .collect()
}

/// Whether the project asks `gos test` to fail on non-canonical
/// formatting (`project.enforce-format`). False outside a project.
#[must_use]
pub(crate) fn project_enforces_format() -> bool {
    project_context()
        .manifest_result()
        .and_then(Result::ok)
        .is_some_and(|manifest| manifest.project.enforce_format)
}

/// Walks up from the cwd looking for the nearest `project.toml`.
/// Returns the directory that contains it (the project root).
pub(crate) fn find_project_root() -> Option<PathBuf> {
    project_context().manifest_dir()
}

/// Default source root for whole-project commands (`check`, `fmt`, `lint`,
/// `test`): the project root, so a package's programs and integration tests
/// are covered beside its library, otherwise the current directory.
pub(crate) fn default_test_root() -> Result<PathBuf> {
    match find_project_root() {
        Some(root) => Ok(root),
        None => std::env::current_dir().context("read current directory"),
    }
}

/// Every unit of the package at `root` whose entry is `entry`: the entry,
/// each `[[bin]]` program, each source of `src/` the package's layout does not
/// reach (a `_`-prefixed scratch file, a `*_test.gos`), and each integration
/// test under `tests/`, which is a program of its own; a project under
/// `tests/` is one unit rooted at its entry, as a package is.
pub(crate) fn package_units(root: &Path, entry: PathBuf) -> Result<Vec<PathBuf>> {
    let mut units = vec![entry.clone()];
    let mut add = |unit: PathBuf| {
        if !units.contains(&unit) {
            units.push(unit);
        }
    };
    for program in bin_units_for(root) {
        add(program);
    }
    let src = root.join("src");
    if src.is_dir() {
        for unit in group_targets_by_project(&collect_lint_targets(&src)?) {
            add(unit);
        }
    }
    let integration = root.join("tests");
    if integration.is_dir() {
        for file in collect_lint_targets(&integration)? {
            add(enclosing_project_entry(&file)
                .filter(|project| *project != entry && project.starts_with(&integration))
                .unwrap_or(file));
        }
    }
    Ok(units)
}

/// Resolves an entry-point command argument to a concrete `.gos` file.
/// `None` uses the nearest project's conventional entry; a directory
/// argument resolves that directory's project entry (so `gos
/// my_project` works); a file argument is used as given.
pub(crate) fn resolve_entry_arg(path: Option<PathBuf>) -> Result<PathBuf> {
    match path {
        None => default_main_entry(),
        Some(p) if p.is_dir() => resolve_project_entry(&p),
        Some(p) => Ok(p),
    }
}

/// The program a run starts: `bin`, the `[[bin]]` program of that name; a
/// file `path` as given; or, for a project, its only `[[bin]]` program, or
/// its conventional entry when it declares none. A project declaring several
/// programs needs `bin` to say which.
pub(crate) fn resolve_program_entry(path: Option<PathBuf>, bin: Option<&str>) -> Result<PathBuf> {
    if bin.is_none()
        && let Some(file) = path.as_ref().filter(|p| !p.is_dir())
    {
        return Ok(file.clone());
    }
    let root = project_root_for_target(path)?;
    let bins = gossamer_pkg::bin_entries(&root);
    match (bin, bins.as_slice()) {
        (Some(name), _) => existing_bin(&root, &bins, name),
        (None, []) => resolve_project_entry(&root),
        (None, [only]) => existing_bin(&root, &bins, &only.name),
        (None, many) => Err(anyhow!(
            "{} declares several programs ({}); pass --bin <NAME>",
            root.join("project.toml").display(),
            many.iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// What a build makes: `bin`, the `[[bin]]` program of that name; a file
/// `path` as given; or, for a project, every `[[bin]]` program it declares
/// (with its library when that declares native artifacts), or its
/// conventional entry when it declares none.
pub(crate) fn resolve_build_entries(
    path: Option<PathBuf>,
    bin: Option<&str>,
) -> Result<Vec<PathBuf>> {
    if bin.is_none()
        && let Some(file) = path.as_ref().filter(|p| !p.is_dir())
    {
        return Ok(vec![file.clone()]);
    }
    let root = project_root_for_target(path)?;
    let bins = gossamer_pkg::bin_entries(&root);
    if let Some(name) = bin {
        return Ok(vec![existing_bin(&root, &bins, name)?]);
    }
    if bins.is_empty() {
        return Ok(vec![resolve_project_entry(&root)?]);
    }
    let mut entries = Vec::with_capacity(bins.len() + 1);
    let native_library = fs::read_to_string(root.join("project.toml"))
        .ok()
        .and_then(|text| gossamer_pkg::Manifest::parse(&text).ok())
        .and_then(|manifest| manifest.lib)
        .is_some_and(|lib| !lib.kind.is_empty());
    if native_library {
        entries.push(resolve_project_entry(&root)?);
    }
    for program in &bins {
        entries.push(existing_bin(&root, &bins, &program.name)?);
    }
    Ok(entries)
}

/// The entries of the `[[bin]]` programs of the project `dir` is in (`dir`
/// itself or its nearest ancestor with a `project.toml`) whose files exist:
/// each is a unit of its own beside the library.
pub(crate) fn bin_units_for(dir: &Path) -> Vec<PathBuf> {
    dir.ancestors()
        .find(|candidate| candidate.join("project.toml").is_file())
        .map(|root| {
            gossamer_pkg::bin_entries(root)
                .into_iter()
                .map(|program| program.entry)
                .filter(|entry| entry.is_file())
                .collect()
        })
        .unwrap_or_default()
}

/// The project root a command's optional directory target names: the
/// directory itself, or the nearest project above the current directory.
fn project_root_for_target(path: Option<PathBuf>) -> Result<PathBuf> {
    match path {
        Some(dir) => {
            if dir.join("project.toml").is_file() {
                Ok(dir)
            } else {
                Err(anyhow!("{} holds no project.toml", dir.display()))
            }
        }
        None => find_project_root().ok_or_else(|| {
            anyhow!(
                "no project.toml found above the current directory; pass a path or run from inside a project"
            )
        }),
    }
}

/// The entry of the `[[bin]]` program `name` among `bins`, which must exist.
fn existing_bin(root: &Path, bins: &[gossamer_pkg::BinEntry], name: &str) -> Result<PathBuf> {
    let Some(program) = bins.iter().find(|b| b.name == name) else {
        let declared: Vec<&str> = bins.iter().map(|b| b.name.as_str()).collect();
        return Err(anyhow!(
            "{} declares no program named {name:?}{}",
            root.join("project.toml").display(),
            if declared.is_empty() {
                String::new()
            } else {
                format!(" (it declares {})", declared.join(", "))
            }
        ));
    };
    if !program.entry.is_file() {
        return Err(anyhow!(
            "[[bin]] {name:?} in {} names {}, which does not exist",
            root.join("project.toml").display(),
            program.entry.display()
        ));
    }
    Ok(program.entry.clone())
}

/// Returns the manifest root containing `entry`, when it belongs to a project.
/// Used by the development supervisor to watch the complete local source tree.
pub(crate) fn project_root_for_entry(entry: &Path) -> Option<PathBuf> {
    entry.parent().and_then(|dir| {
        dir.ancestors()
            .find(|candidate| candidate.join("project.toml").is_file())
            .map(Path::to_path_buf)
    })
}

/// Discovers every transitive local `path` dependency of `entry`'s project.
/// This shares the traversal used by [`read_entry_unit`] so the development
/// watcher observes exactly the source trees included in a bundled revision.
pub(crate) fn local_path_dependency_roots(entry: &Path) -> Vec<PathBuf> {
    let mut visited = Vec::new();
    let mut worklist = Vec::new();
    let root = gossamer_pkg::bundle::project_root_of(entry);
    gossamer_pkg::bundle::collect_path_deps(entry, &root, &mut visited, &mut worklist);
    while let Some((_, dep_entry)) = worklist.pop() {
        gossamer_pkg::bundle::collect_path_deps(&dep_entry, &root, &mut visited, &mut worklist);
    }
    visited
}

/// Default entry point for whole-project run/build commands.
/// Resolves via [`resolve_project_entry`] from the nearest project
/// root; returns `Err` with a useful diagnostic otherwise.
pub(crate) fn default_main_entry() -> Result<PathBuf> {
    let root = find_project_root().ok_or_else(|| {
        anyhow!(
            "no project.toml found above the current directory; pass a path or run from inside a project"
        )
    })?;
    resolve_project_entry(&root)
}

/// Entry-point resolution for a project root, as
/// [`gossamer_pkg::resolve_project_entry`] defines it.
///
/// # Errors
///
/// Propagates the package layer's diagnostic when the root declares a
/// missing entry, holds several candidates, or holds none.
pub(crate) fn resolve_project_entry(root: &Path) -> Result<PathBuf> {
    gossamer_pkg::resolve_project_entry(root).map_err(|err| anyhow!("{err}"))
}

/// Collapses every target that belongs to a project down to that project's
/// entry, keeping loose sources as themselves. The result is deduplicated
/// and keeps the sweep's order, so each project is checked once, as the unit
/// `gos run` and `gos build` compile it.
pub(crate) fn group_targets_by_project(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::with_capacity(files.len());
    for file in files {
        let target = enclosing_project_entry(file).unwrap_or_else(|| file.clone());
        if !out.contains(&target) {
            out.push(target);
        }
    }
    out
}

/// The entry of the nearest project above `file`, when it has one.
pub(crate) fn enclosing_project_entry(file: &Path) -> Option<PathBuf> {
    gossamer_pkg::enclosing_project_entry(file)
}

/// Recursively gathers every `.gos` file under `root`. If `root`
/// names a single file, returns it as a one-element list. A folder below
/// `root` named `target` or `vendor`, or hidden, holds build output or
/// fetched packages rather than the project's sources, and is skipped.
pub(crate) fn collect_lint_targets(root: &PathBuf) -> Result<Vec<PathBuf>> {
    let meta = fs::metadata(root).map_err(|e| friendly_io_error(e, root))?;
    if meta.is_file() {
        return Ok(vec![root.clone()]);
    }
    let mut out = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("read_dir {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name != "target" && name != "vendor" && !name.starts_with('.') {
                    stack.push(path);
                }
            } else if path.extension().and_then(|s| s.to_str()) == Some("gos") {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Picks the default binary name for a build, matching Rust's
/// `cargo build` rule: derive from the package name, not the
/// source filename. When the source sits inside a project (a
/// `project.toml` is found by walking parents), the binary takes
/// the last `/`-separated segment of `[project] id`. Loose-file
/// builds with no manifest fall back to the source stem.
pub(crate) fn default_unit_name(file: &Path) -> String {
    if let Some(program) = gossamer_pkg::bin_entry_for(file) {
        return program.name;
    }
    if let Some(manifest_path) = gossamer_pkg::find_manifest(file)
        && let Ok(text) = fs::read_to_string(&manifest_path)
        && let Ok(manifest) = gossamer_pkg::Manifest::parse(&text)
    {
        return manifest.project.id.tail().to_string();
    }
    file.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("main")
        .to_string()
}

/// Resolves the build output path.
///
/// Resolution order (first hit wins):
/// 1. `project.output` in the nearest enclosing `project.toml`
///    (relative paths resolve against the manifest's directory).
/// 2. `<project-root>/target/{debug,release}/<unit>`.
/// 3. `<source-dir>/target/{debug,release}/<unit>` for loose-file
///    builds with no manifest.
///
/// `target_is_windows` names the *produced binary's* OS, which is the
/// host's only for a native build - a `--target` cross build is always
/// Linux (the only OS `gos build` can cross-produce), regardless of which
/// OS the compiler itself runs on. Using `cfg!(windows)` (the host) here
/// unconditionally would misname a Linux binary cross-built from a
/// Windows host with a trailing `.exe`.
pub(crate) fn resolve_output_path(
    file: &Path,
    unit_name: &str,
    release: bool,
    target_is_windows: bool,
) -> Result<PathBuf> {
    // A `[[bin]]` program is named by its own entry; `project.output` names
    // the project's conventional program.
    if let Some(program) = gossamer_pkg::bin_entry_for(file) {
        let profile = if release { "release" } else { "debug" };
        let target_dir = program.root.join("target").join(profile);
        fs::create_dir_all(&target_dir)
            .map_err(|e| anyhow!("creating {}: {e}", target_dir.display()))?;
        stamp_build_dir(&program.root.join("target"));
        return Ok(target_dir.join(platform_exe_name(unit_name, target_is_windows)));
    }
    if let Some(manifest_path) = gossamer_pkg::find_manifest(file) {
        let manifest_text =
            fs::read_to_string(&manifest_path).map_err(|e| friendly_io_error(e, &manifest_path))?;
        let manifest = gossamer_pkg::Manifest::parse(&manifest_text)
            .with_context(|| format!("parsing {}", manifest_path.display()))?;
        if let Some(output) = manifest.project.output {
            let mut raw = PathBuf::from(&output);
            // A manifest `output` with no extension still needs the
            // platform executable suffix on Windows, or the linker
            // writes a non-runnable extensionless file. An explicit
            // extension (`tool.exe`, `tool.bin`) is left untouched.
            if target_is_windows && raw.extension().is_none() {
                raw.set_extension("exe");
            }
            let resolved = if raw.is_absolute() {
                raw
            } else {
                manifest_path
                    .parent()
                    .map_or_else(|| raw.clone(), |dir| dir.join(&raw))
            };
            return Ok(resolved);
        }
        if let Some(root) = manifest_path.parent() {
            let profile = if release { "release" } else { "debug" };
            let target_dir = root.join("target").join(profile);
            fs::create_dir_all(&target_dir)
                .map_err(|e| anyhow!("creating {}: {e}", target_dir.display()))?;
            stamp_build_dir(&root.join("target"));
            return Ok(target_dir.join(platform_exe_name(unit_name, target_is_windows)));
        }
    }
    let parent = file.parent().filter(|p| !p.as_os_str().is_empty());
    let base = parent.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let profile = if release { "release" } else { "debug" };
    let target_dir = base.join("target").join(profile);
    fs::create_dir_all(&target_dir)
        .map_err(|e| anyhow!("creating {}: {e}", target_dir.display()))?;
    stamp_build_dir(&base.join("target"));
    Ok(target_dir.join(platform_exe_name(unit_name, target_is_windows)))
}

/// Name of the stamp `gos build` leaves at the root of a `target/`
/// directory it writes into.
pub(crate) const BUILD_DIR_STAMP: &str = ".gos-build";

/// Marks `dir` as a `target/` directory this toolchain writes binaries
/// into, so `gos clean` can tell one it owns from one another build
/// system created under the same conventional name. A stamp that cannot
/// be written is not an error: the only consequence is that `gos clean`
/// leaves the directory alone.
pub(crate) fn stamp_build_dir(dir: &Path) {
    let stamp = dir.join(BUILD_DIR_STAMP);
    if stamp.exists() {
        return;
    }
    let _ = fs::write(
        &stamp,
        b"This directory holds `gos build` output and is removed by `gos clean`.\n",
    );
}

/// Binary name with the correct platform extension: `stem.exe` when the
/// *produced binary's* target OS is Windows, bare `stem` otherwise. See
/// [`resolve_output_path`] for why this is not simply `cfg!(windows)`.
pub(crate) fn platform_exe_name(stem: &str, target_is_windows: bool) -> String {
    if target_is_windows {
        format!("{stem}.exe")
    } else {
        stem.to_owned()
    }
}

/// Returns the path the REPL uses to persist line-edit history
/// across sessions. Prefers `$GOSSAMER_HISTORY` → `$XDG_STATE_HOME/
/// gossamer/history` → `$HOME/.gossamer_history`. `None` is returned
/// only when no reasonable home directory can be discovered, in
/// which case history is kept in-memory for the current session.
pub(crate) fn repl_history_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("GOSSAMER_HISTORY") {
        return Some(PathBuf::from(explicit));
    }
    if let Ok(state) = std::env::var("XDG_STATE_HOME") {
        let mut path = PathBuf::from(state);
        path.push("gossamer");
        let _ = fs::create_dir_all(&path);
        path.push("history");
        return Some(path);
    }
    if let Ok(home) = std::env::var("HOME") {
        let mut path = PathBuf::from(home);
        path.push(".gossamer_history");
        return Some(path);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_project(tag: &str, manifest: &str, files: &[&str]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("gos-entry-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("project.toml"), manifest).unwrap();
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "fn main() { }\n").unwrap();
        }
        root
    }

    const MANIFEST: &str = "[project]\nid = \"example.com/widget\"\nversion = \"0.1.0\"\n";

    #[test]
    fn entry_prefers_src_main() {
        let root = scratch_project("srcmain", MANIFEST, &["src/main.gos", "widget.gos"]);
        assert_eq!(
            resolve_project_entry(&root).unwrap(),
            root.join("src").join("main.gos")
        );
    }

    #[test]
    fn entry_falls_back_to_manifest_id_name() {
        let root = scratch_project("idname", MANIFEST, &["widget.gos", "helper.gos"]);
        assert_eq!(
            resolve_project_entry(&root).unwrap(),
            root.join("widget.gos")
        );
    }

    #[test]
    fn entry_uses_sole_candidate() {
        let root = scratch_project(
            "sole",
            MANIFEST,
            &["tool.gos", "_scratch.gos", "x_test.gos"],
        );
        assert_eq!(resolve_project_entry(&root).unwrap(), root.join("tool.gos"));
    }

    #[test]
    fn entry_project_context_comes_from_entry_not_cwd() {
        let root = scratch_project(
            "entryctx",
            &format!(
                "[project]\nid = \"example.com/entryctx\"\nversion = \"0.1.0\"\n\
                 gossamer-version = \"v{}\"\n[rust-bindings]\naddlib = {{ path = \"bindings/addlib\" }}\n",
                env!("CARGO_PKG_VERSION")
            ),
            &["src/main.gos"],
        );
        let ctx = project_context_for_entry(&root.join("src").join("main.gos"));
        assert_eq!(ctx.manifest_dir().as_deref(), Some(root.as_path()));
        assert!(
            ctx.manifest_result()
                .and_then(std::result::Result::ok)
                .is_some_and(|manifest| manifest.rust_bindings.contains_key("addlib"))
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn entry_ambiguity_lists_candidates() {
        let root = scratch_project("ambig", MANIFEST, &["alpha.gos", "beta.gos"]);
        let err = resolve_project_entry(&root).unwrap_err().to_string();
        assert!(err.contains("alpha.gos"), "missing candidate in: {err}");
        assert!(err.contains("beta.gos"), "missing candidate in: {err}");
    }

    #[test]
    fn entry_errors_when_no_sources() {
        let root = scratch_project("empty", MANIFEST, &[]);
        let err = resolve_project_entry(&root).unwrap_err().to_string();
        assert!(err.contains("no .gos source"), "unexpected: {err}");
    }

    #[test]
    fn source_resolution_preserves_existing_explicit_paths() {
        let dir = std::env::temp_dir().join(format!("gos-source-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let extensionless = dir.join("tool");
        let explicit = dir.join("tool.py");
        let inferred = dir.join("tool.gos");
        for path in [&extensionless, &explicit, &inferred] {
            fs::write(path, "fn main() {}\n").unwrap();
        }

        assert_eq!(resolve_gos_source(&extensionless), extensionless);
        assert_eq!(resolve_gos_source(&explicit), explicit);
        let missing_extensionless = dir.join("missing");
        let missing_gos = dir.join("missing.gos");
        fs::write(&missing_gos, "fn main() {}\n").unwrap();
        assert_eq!(resolve_gos_source(&missing_extensionless), missing_gos);

        let _ = fs::remove_dir_all(&dir);
    }
}
