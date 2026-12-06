//! Workspace automation entry point.
//! Invoked via `cargo xtask <command>`. Current subcommands:
//!
//! The documentation lives in its own repository (gossamer-docs). The page
//! generators write into the docs tree named by `--docs DIR` (that
//! repository's `docs/`), and `--check` compares instead of writing:
//! - `docs-stdlib` - regenerate `stdlib.md` from the `gossamer_std`
//!   manifest so the rendered reference page tracks the single source
//!   of truth.
//! - `docs-lints` - regenerate `toolchain/lints.md` from the
//!   `gossamer-lint` crate's `DAY_ONE_LINTS` + `lint_explanation`.
//! - `docs-diagnostics` - regenerate `toolchain/diagnostics.md` from
//!   `gossamer-diagnostics` code registry.
//! - `stdlib-coverage` - regenerate `stdlib_coverage.md` from the
//!   per-module support state recorded in `STDLIB_SUPPORT`.
//! - `docs-llm` - regenerate `llms.txt` and `llms-full.txt` at the
//!   workspace root and, given `--docs`, the machine-readable
//!   public-stdlib catalogue under `api/` for LLM and MCP consumers.
//! - `docs-all` - run every page generator above in one invocation:
//!   all but `llms.txt` and `llms-full.txt`, which belong to this
//!   repository and `docs-llm` keeps.
//! - `schema` - regenerate `benchmarks/frontend_parser/schema/blob.json`,
//!   the frontend blob's schema, and the parser benchmarks' generated AST,
//!   from the serde types the cache encodes.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

mod schema;

use anyhow::{Context, Result};
use gossamer_std::{StdItemKind, StdModule, modules};
use serde::Serialize;

/// Entry point that dispatches to the requested xtask subcommand.
fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => {
            println!("usage: cargo xtask <subcommand>");
            println!("subcommands:");
            println!("  docs-stdlib --docs DIR [--check]       regenerate DIR/stdlib.md");
            println!("  docs-lints --docs DIR [--check]        regenerate DIR/toolchain/lints.md");
            println!(
                "  docs-diagnostics --docs DIR [--check]  regenerate DIR/toolchain/diagnostics.md"
            );
            println!("  stdlib-coverage --docs DIR [--check]   regenerate DIR/stdlib_coverage.md");
            println!(
                "  docs-llm [--docs DIR] [--check]        regenerate llms.txt, llms-full.txt and DIR/api/"
            );
            println!("  docs-all --docs DIR [--check]          run every page generator under DIR");
            println!("  item-fixtures [--check]  regenerate the ITEM_FIXTURES ledger");
            println!("  lint-budget         tally #[allow(...)] sites per crate");
            println!("  audit-allows        list every #[allow(...)] with surrounding context");
            println!("  migrate-struct-constructors <PATH>  rewrite braced struct constructors");
            Ok(())
        }
        Some(command @ ("docs-stdlib" | "docs-lints" | "docs-diagnostics" | "stdlib-coverage")) => {
            let options = DocsOptions::parse(&args[1..])?;
            let docs = options.docs_dir(command)?;
            let outputs = match command {
                "docs-stdlib" => stdlib_docs(docs),
                "docs-lints" => lint_docs(docs),
                "docs-diagnostics" => diagnostic_docs(docs),
                _ => stdlib_coverage(docs),
            };
            sync_outputs(&outputs, options.check, command)
        }
        Some("docs-llm") => {
            let options = DocsOptions::parse(&args[1..])?;
            let mut outputs = llm_files(&locate_workspace_root()?)?;
            if let Some(docs) = &options.docs {
                outputs.extend(api_catalogs(docs)?);
            }
            sync_outputs(&outputs, options.check, "docs-llm")
        }
        Some("docs-all") => {
            let options = DocsOptions::parse(&args[1..])?;
            let docs = options.docs_dir("docs-all")?;
            let mut outputs = stdlib_docs(docs);
            outputs.extend(lint_docs(docs));
            outputs.extend(diagnostic_docs(docs));
            outputs.extend(stdlib_coverage(docs));
            outputs.extend(api_catalogs(docs)?);
            sync_outputs(&outputs, options.check, "docs-all")
        }
        Some("schema") => schema::export(args.get(1).map(String::as_str) == Some("--check")),
        Some("item-fixtures") => {
            regenerate_item_fixtures(args.get(1).map(String::as_str) == Some("--check"))
        }
        Some("lint-budget") => report_lint_budget(),
        Some("audit-allows") => audit_allows(),
        Some("migrate-struct-constructors") => {
            let path = args
                .get(1)
                .context("migrate-struct-constructors requires a path")?;
            migrate_struct_constructors(Path::new(path))
        }
        Some(other) => {
            eprintln!("xtask: unknown subcommand {other:?}");
            std::process::exit(2);
        }
    }
}

fn migrate_struct_constructors(path: &Path) -> Result<()> {
    let mut files = Vec::new();
    collect_gos_files(path, &mut files)?;
    for file in files {
        let source =
            fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        let mut map = gossamer_lex::SourceMap::new();
        let file_id = map.add_file(file.display().to_string(), source.clone());
        let migrated =
            gossamer_parse::autoderive::migrate_braced_struct_constructors(&source, file_id)
                .map_err(|diags| {
                    anyhow::anyhow!("{} parse error(s) in {}", diags.len(), file.display())
                })?;
        if migrated != source {
            fs::write(&file, migrated).with_context(|| format!("writing {}", file.display()))?;
            println!("xtask: migrated {}", file.display());
        }
    }
    Ok(())
}

fn collect_gos_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_file() {
        if path.extension().is_some_and(|ext| ext == "gos") {
            out.push(path.to_path_buf());
        }
        return Ok(());
    }
    for entry in fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
        let entry = entry?;
        collect_gos_files(&entry.path(), out)?;
    }
    Ok(())
}

/// Each generated file with the text its generator writes there.
type Outputs = Vec<(PathBuf, String)>;

/// The flags the docs generators take.
#[derive(Debug, Default)]
struct DocsOptions {
    /// The documentation tree the pages are written into.
    docs: Option<PathBuf>,
    /// Compare with the files on disk instead of writing them.
    check: bool,
}

impl DocsOptions {
    fn parse(args: &[String]) -> Result<Self> {
        let mut options = Self::default();
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--check" => options.check = true,
                "--docs" => {
                    let dir = rest.next().context("--docs needs a directory")?;
                    options.docs = Some(PathBuf::from(dir));
                }
                other => anyhow::bail!("unknown argument {other:?}"),
            }
        }
        Ok(options)
    }

    fn docs_dir(&self, command: &str) -> Result<&Path> {
        self.docs.as_deref().with_context(|| {
            format!("{command} needs --docs DIR, the docs/ directory of a gossamer-docs checkout")
        })
    }
}

/// Writes each output, or with `check` fails naming every file whose
/// contents differ from what `command` would write.
fn sync_outputs(outputs: &Outputs, check: bool, command: &str) -> Result<()> {
    if check {
        let drift: Vec<String> = outputs
            .iter()
            .filter(|(path, generated)| {
                fs::read_to_string(path).map_or(true, |on_disk| on_disk != *generated)
            })
            .map(|(path, _)| path.display().to_string())
            .collect();
        if drift.is_empty() {
            println!("xtask: {command} is in sync ({} files)", outputs.len());
            return Ok(());
        }
        anyhow::bail!(
            "generated documentation drift: {} (run `cargo xtask {command}` with the same --docs)",
            drift.join(", ")
        );
    }
    for (path, generated) in outputs {
        let parent = path.parent().context("generated file has a parent")?;
        fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
        fs::write(path, generated).with_context(|| format!("writing {}", path.display()))?;
        println!("xtask: wrote {}", path.display());
    }
    Ok(())
}

/// `stdlib.md`, rendered from [`gossamer_std::modules`]. The page starts
/// with a marker line so the regeneration is idempotent and consumers can
/// diff against the previous version.
fn stdlib_docs(docs: &Path) -> Outputs {
    vec![(docs.join("stdlib.md"), render_stdlib_page(modules()))]
}

/// Walks parent directories from `CARGO_MANIFEST_DIR` until it finds
/// one containing a workspace-root `Cargo.toml`.
fn locate_workspace_root() -> Result<PathBuf> {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").map_or_else(|_| PathBuf::from("."), PathBuf::from);
    let mut cursor: &Path = &manifest_dir;
    loop {
        if cursor.join("Cargo.lock").exists() {
            return Ok(cursor.to_path_buf());
        }
        match cursor.parent() {
            Some(parent) => cursor = parent,
            None => {
                anyhow::bail!(
                    "could not locate workspace root from {}",
                    manifest_dir.display()
                );
            }
        }
    }
}

/// Versioned, deterministic catalogue consumed by documentation tools.
///
/// The manifest owns the public name, kind, and description. The checker owns
/// function signatures. Entries that cannot yet meet the runnable-example
/// contract remain in this catalogue but are explicitly marked `catalog_only`;
/// they must not be copied into `llms-full.txt` as if they were verified.
#[derive(Debug, Serialize)]
struct PublicApiCatalog {
    schema_version: u32,
    entries: Vec<PublicApiEntry>,
}

/// One joined source-facing public API record.
#[derive(Debug, Serialize)]
struct PublicApiEntry {
    /// Stable identifier for MCP and diagnostic links.
    id: String,
    /// Canonical, fully-qualified Gossamer path.
    name: String,
    /// Source item classification, never inferred from a Rust `pub` item.
    kind: &'static str,
    /// Checker-owned source signature for functions; absent means no guess.
    signature: Option<&'static str>,
    /// Manifest-owned one-sentence description.
    description: &'static str,
    /// Lifecycle status inherited from the canonical manifest record.
    lifecycle: &'static str,
    /// Item-level tier evidence is not available yet, so this is explicit.
    tier_support: [&'static str; 3],
    /// Platform evidence is not available at item granularity yet.
    platform_support: &'static str,
    /// Documented resource or semantic limits, when item metadata gains them.
    limits: Vec<String>,
    /// Intent-oriented cookbook identifiers, when verified recipes land.
    cookbook_tags: Vec<String>,
    /// Stable docs source anchor.
    doc_anchor: String,
    /// Stable runnable fixture ID; absent entries cannot enter the full reference.
    example_id: Option<String>,
    /// `catalog_only` until a standalone checked/run/built example exists.
    reference_status: &'static str,
}

/// Where the documentation site is published; the LLM index links into it.
const DOCS_URL: &str = "https://gossamer-lang.org/docs/";

/// `llms.txt` and `llms-full.txt` at the workspace root: the index and the
/// compact reference agents reading this repository start from.
fn llm_files(workspace_root: &Path) -> Result<Outputs> {
    let catalogue = build_public_api_catalog()?;
    let skill_card = fs::read_to_string(workspace_root.join("SKILL.md"))
        .context("reading checked LLM primer SKILL.md")?;
    Ok(vec![
        (
            workspace_root.join("llms.txt"),
            render_llms_index(&catalogue),
        ),
        (
            workspace_root.join("llms-full.txt"),
            render_llms_full(&catalogue, &skill_card)?,
        ),
    ])
}

/// The machine-readable stdlib and cookbook catalogues under the docs tree's
/// `api/`, which the site publishes at `api/*.json`.
fn api_catalogs(docs: &Path) -> Result<Outputs> {
    let catalogue = build_public_api_catalog()?;
    Ok(vec![
        (
            docs.join("api/stdlib.json"),
            serialize_public_api_catalog(&catalogue)?,
        ),
        (
            docs.join("api/cookbook.json"),
            render_empty_cookbook_catalog(),
        ),
    ])
}

/// Joins canonical manifest records to checker signatures without scraping Rust
/// implementation details. A missing or duplicate function signature aborts
/// generation, making documentation drift a build failure rather than a guess.
fn build_public_api_catalog() -> Result<PublicApiCatalog> {
    let records = gossamer_std::item_records();
    let function_paths: std::collections::HashSet<String> = records
        .iter()
        .filter(|item| item.kind == StdItemKind::Function)
        .map(|item| item.path.clone())
        .collect();
    let mut seen_signatures = std::collections::HashSet::new();
    for signature in gossamer_types::STD_FUNCTION_SIGNATURES {
        let path = format!("{}::{}", signature.module_path, signature.name);
        if !seen_signatures.insert(path.clone()) {
            anyhow::bail!("duplicate checker signature for {path}");
        }
        // A retired or internal item keeps its signature so the tiers still
        // resolve it, and is left out of the public records on purpose.
        let hidden = gossamer_std::registry::retired_item(&path).is_some()
            || gossamer_std::registry::is_internal(signature.module_path, signature.name);
        if !function_paths.contains(&path) && !hidden {
            anyhow::bail!("checker signature has no canonical manifest function: {path}");
        }
    }

    let mut entries = Vec::new();
    for item in records {
        let signature = if item.kind == StdItemKind::Function {
            Some(
                gossamer_types::stdlib_function_signature(item.module_path, item.name)
                    .with_context(|| format!("missing checker signature for {}", item.path))?,
            )
        } else {
            None
        };
        entries.push(PublicApiEntry {
            id: public_api_id(&item.path),
            name: item.path,
            kind: public_api_kind(item.kind),
            signature,
            description: item.doc,
            lifecycle: item.status.tag(),
            tier_support: ["not_audited", "not_audited", "not_audited"],
            platform_support: "not_audited",
            limits: Vec::new(),
            cookbook_tags: Vec::new(),
            doc_anchor: format!("stdlib.md#{}", module_anchor(item.module_path)),
            example_id: None,
            reference_status: "catalog_only",
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    if entries.windows(2).any(|pair| pair[0].name == pair[1].name) {
        anyhow::bail!("duplicate canonical public API name in manifest");
    }
    Ok(PublicApiCatalog {
        schema_version: 1,
        entries,
    })
}

/// Serializes the public catalogue with no timestamp or other volatile value.
fn serialize_public_api_catalog(catalogue: &PublicApiCatalog) -> Result<String> {
    let mut json =
        serde_json::to_string_pretty(catalogue).context("serializing LLM API catalogue")?;
    json.push('\n');
    Ok(json)
}

/// Compatibility helper for callers/tests that need the checked-in JSON bytes.
#[cfg(test)]
fn render_public_api_catalog() -> Result<String> {
    serialize_public_api_catalog(&build_public_api_catalog()?)
}

/// Empty, versioned recipe registry. Recipes are intentionally absent until
/// their standalone check/run/build fixtures exist; this keeps the LLM index
/// link-stable without pretending that a prose snippet is verified.
fn render_empty_cookbook_catalog() -> String {
    "{\n  \"schema_version\": 1,\n  \"recipes\": []\n}\n".to_string()
}

/// Generates the small root LLM discovery index rather than a second primer.
fn render_llms_index(catalogue: &PublicApiCatalog) -> String {
    format!(
        "# Gossamer\n\nGossamer is a Rust-flavoured language with goroutines and deterministic memory management; use `gos` to check, execute, build, test, format, and query programs. This generated index points models and agents at the reviewed primer and canonical API data.\n\n- [Compact LLM reference](llms-full.txt)\n- [Reviewed skill card](SKILL.md)\n- [Machine-readable stdlib API catalog]({DOCS_URL}api/stdlib.json) ({entries} entries)\n- [Cookbook registry]({DOCS_URL}api/cookbook.json) (recipes appear only after fixture verification)\n- [Language specification](SPEC.md)\n- [Examples](examples/)\n- [Examples guide]({DOCS_URL}examples/)\n\n## Tooling\n\nUse `gos check FILE` before `gos run FILE`; validate compiled behavior with `gos run --native FILE`. For agent integration, run `gos mcp` over stdio, then use its `check`, `execute`, `build`, `doc`, `explain`, and semantic-navigation tools.\n",
        entries = catalogue.entries.len()
    )
}

/// Maximum size for the pasteable reference. The cap leaves room for a compact
/// primer while preventing an accidental docs-site dump from entering context.
const MAX_LLM_FULL_BYTES: usize = 200_000;

/// Renders the compact, scoped LLM reference. An API entry requires a stable
/// example ID before it is emitted here; catalog-only entries remain available
/// to structured tooling but are not elevated to a prose recommendation.
fn render_llms_full(catalogue: &PublicApiCatalog, skill_card: &str) -> Result<String> {
    let verified_entries = catalogue
        .entries
        .iter()
        .filter(|entry| entry.example_id.is_some() && entry.reference_status == "verified")
        .count();
    let mut out = format!(
        "# Gossamer LLM Reference\n\nGenerated from `SKILL.md` and the stdlib API catalog ({DOCS_URL}api/stdlib.json). This is deliberately scoped: only catalog entries with a standalone executable example and explicit verified status may appear as API recommendations.\n\n## Language primer\n\n{skill_card}\n\n## Verified API reference\n\n"
    );
    if verified_entries == 0 {
        out.push_str(
            "No stdlib entry is eligible for this section yet. Consult the structured \
             [stdlib API catalog](https://gossamer-lang.org/docs/api/stdlib.json) with `gos check`/`gos`; \
             its entries are deliberately quarantined until their fixtures and tier evidence land.\n",
        );
    }
    if out.len() > MAX_LLM_FULL_BYTES {
        anyhow::bail!(
            "llms-full.txt is {} bytes, above the {} byte budget",
            out.len(),
            MAX_LLM_FULL_BYTES
        );
    }
    Ok(out)
}

#[cfg(test)]
mod llm_catalog_tests {
    use super::*;

    #[test]
    fn public_api_catalog_is_deterministic_and_has_no_guessed_function_signatures() {
        let json = render_public_api_catalog().expect("manifest/signature join must be valid");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(value["schema_version"], 1);
        let entries = value["entries"].as_array().expect("entries array");
        assert!(entries.windows(2).all(|pair| {
            pair[0]["name"].as_str().expect("entry name")
                < pair[1]["name"].as_str().expect("entry name")
        }));
        assert!(
            entries
                .iter()
                .all(|entry| { entry["kind"] != "function" || entry["signature"].is_string() })
        );
        assert!(entries.iter().all(|entry| entry["example_id"].is_null()));
        assert!(
            entries
                .iter()
                .all(|entry| entry["reference_status"] == "catalog_only")
        );
    }

    #[test]
    fn scoped_llm_outputs_link_to_the_catalog_without_promoting_quarantined_entries() {
        let catalogue = build_public_api_catalog().expect("valid catalogue");
        let index = render_llms_index(&catalogue);
        for link in [
            "llms-full.txt",
            "SKILL.md",
            "https://gossamer-lang.org/docs/api/stdlib.json",
            "https://gossamer-lang.org/docs/api/cookbook.json",
            "SPEC.md",
            "examples/",
        ] {
            assert!(index.contains(link), "index is missing {link}");
        }
        assert_eq!(
            render_empty_cookbook_catalog(),
            "{\n  \"schema_version\": 1,\n  \"recipes\": []\n}\n"
        );
        let full = render_llms_full(&catalogue, "# Reviewed primer\n")
            .expect("compact reference within size budget");
        assert!(full.len() <= MAX_LLM_FULL_BYTES);
        assert!(full.contains("No stdlib entry is eligible"));
    }
}

/// Converts a canonical public path into a stable, URL-safe identifier.
fn public_api_id(path: &str) -> String {
    path.replace("::", "-").replace('_', "-")
}

/// JSON spelling for the manifest's closed item-kind enum.
const fn public_api_kind(kind: StdItemKind) -> &'static str {
    match kind {
        StdItemKind::Function => "function",
        StdItemKind::Type => "type",
        StdItemKind::Trait => "trait",
        StdItemKind::Builtin => "builtin",
        StdItemKind::Const => "const",
    }
}

/// Tallies `#[allow(...)]` and `#![allow(...)]` sites across the
/// workspace by crate. Prints a one-line-per-crate summary plus a
/// total. Used as a regression gauge: every PR that adds an `allow`
/// owes a reason comment, and the total should not climb.
fn report_lint_budget() -> Result<()> {
    let workspace_root = locate_workspace_root()?;
    let crates_dir = workspace_root.join("crates");
    let mut crate_dirs: Vec<PathBuf> = fs::read_dir(&crates_dir)
        .with_context(|| format!("read {}", crates_dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    crate_dirs.push(workspace_root.join("xtask"));
    crate_dirs.sort();
    let mut grand_total = 0usize;
    let mut rows: Vec<(String, usize)> = Vec::new();
    for dir in &crate_dirs {
        let count = count_allows_in(dir)?;
        let name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .to_string();
        rows.push((name, count));
        grand_total += count;
    }
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let pad = rows.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    println!("crate{:width$}  allows", "", width = pad.saturating_sub(5));
    for (name, count) in &rows {
        if *count == 0 {
            continue;
        }
        println!("{name:<pad$}  {count:>5}");
    }
    println!("{:-<width$}", "", width = pad + 9);
    println!("{:<pad$}  {grand_total:>5}", "total");
    Ok(())
}

/// Walks every `*.rs` file under `dir` and counts attribute `#[allow(`
/// occurrences (item- and crate-level). Approximates the real total -
/// macros may expand into more - but is the right surface to track at
/// the source level.
fn count_allows_in(dir: &Path) -> Result<usize> {
    let mut total = 0usize;
    for entry in walk_rs_files(dir) {
        let body =
            fs::read_to_string(&entry).with_context(|| format!("read {}", entry.display()))?;
        for line in body.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("#[allow(") || trimmed.starts_with("#![allow(") {
                total += 1;
            }
        }
    }
    Ok(total)
}

/// Prints every `#[allow(...)]` / `#![allow(...)]` site in the
/// workspace with a few lines of context, so reviewers can verify
/// each one carries a `reason = "..."` justification or a comment.
fn audit_allows() -> Result<()> {
    let workspace_root = locate_workspace_root()?;
    let mut targets: Vec<PathBuf> =
        vec![workspace_root.join("crates"), workspace_root.join("xtask")];
    targets.sort();
    for root in &targets {
        for entry in walk_rs_files(root) {
            let rel = entry
                .strip_prefix(&workspace_root)
                .unwrap_or(entry.as_path());
            let Ok(body) = fs::read_to_string(&entry) else {
                continue;
            };
            let lines: Vec<&str> = body.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("#[allow(") || trimmed.starts_with("#![allow(") {
                    println!("--- {}:{} ---", rel.display(), i + 1);
                    let from = i.saturating_sub(2);
                    let to = (i + 4).min(lines.len());
                    for (j, src) in lines[from..to].iter().enumerate() {
                        let marker = if from + j == i { ">>" } else { "  " };
                        println!("{marker} {:>4}  {src}", from + j + 1);
                    }
                    println!();
                }
            }
        }
    }
    Ok(())
}

/// Yields every `*.rs` path under `root`, skipping `target/` and any
/// dot-prefixed directory.
fn walk_rs_files(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if path.is_dir() {
                if name == "target" || name.starts_with('.') {
                    continue;
                }
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Renders the stdlib reference page as Markdown.
fn render_stdlib_page(modules: &[StdModule]) -> String {
    let mut out = String::new();
    writeln!(out, "<!-- generated by `cargo xtask docs-stdlib` -->").unwrap();
    writeln!(out, "# Standard library").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "This is the Gossamer {version} standard library reference.\n\
         Gossamer's standard library ships as a Rust-implemented host\n\
         crate (`gossamer-std`) with a manifest describing every\n\
         module and item. This page is auto-generated from that\n\
         manifest via `cargo xtask docs-stdlib`; hand edits are\n\
         overwritten on the next regeneration.",
        version = env!("CARGO_PKG_VERSION")
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "The manifest itself lives at [`crates/gossamer-std/src/manifest.rs`](\
         https://github.com/gossamer-lang/gossamer/blob/main/crates/gossamer-std/src/manifest.rs)."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Names available without any import - the print macros, `spawn`, \
         assertions, and the prelude types - are listed on the \
         [Prelude page](prelude.md)."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Every module listed below requires an explicit `use`, such as \
         `use std::env` before calling `env::args()`. Importing one module \
         does not implicitly import sibling modules or its individual functions."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Receiver methods on built-in types such as `String`, `Vec`, \
         `Map`, `Option`, and `Result` are listed in \
         [Methods by type](method_support.md)."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(out, "## Modules").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "| Module | Items | Summary |").unwrap();
    writeln!(out, "|--------|------:|---------|").unwrap();
    let mut sorted: Vec<&StdModule> = modules.iter().filter(|m| !m.is_retired()).collect();
    sorted.sort_by_key(|m| m.path);
    for module in &sorted {
        writeln!(
            out,
            "| [`{path}`](#{anchor}) | {count} | {summary} |",
            path = module.path,
            anchor = module_anchor(module.path),
            count = module.public_items().count(),
            summary = module.summary,
        )
        .unwrap();
    }
    writeln!(out).unwrap();
    for module in &sorted {
        write_module_section(&mut out, module);
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

/// Emits one module's detail block - heading, summary, item table.
fn write_module_section(out: &mut String, module: &StdModule) {
    writeln!(out, "## `{}`", module.path).unwrap();
    writeln!(out).unwrap();
    writeln!(out, "{}", module.summary).unwrap();
    writeln!(out).unwrap();
    let mut items: Vec<&gossamer_std::StdItem> = module.public_items().collect();
    if items.is_empty() {
        writeln!(out, "*No items exported yet.*").unwrap();
        writeln!(out).unwrap();
        return;
    }
    writeln!(out, "| Item | Kind | Doc |").unwrap();
    writeln!(out, "|------|------|-----|").unwrap();
    items.sort_by_key(|i| (kind_rank(i.kind), i.name));
    for item in items {
        writeln!(
            out,
            "| `{name}` | {kind} | {doc} |",
            name = item.name,
            kind = kind_label(item.kind),
            doc = item.doc,
        )
        .unwrap();
    }
    writeln!(out).unwrap();
}

/// Slug for a module path matching python-markdown's `toc` anchor for the
/// section heading. `toc` keeps `[A-Za-z0-9_-]` (underscore is a word
/// character), so module paths like `std::collections::ordered_vec` must
/// retain the `_` to resolve against the generated `#stdcollectionsordered_vec`.
fn module_anchor(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            'A'..='Z' => out.push(ch.to_ascii_lowercase()),
            'a'..='z' | '0'..='9' | '-' | '_' => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Human-friendly column label for a manifest `StdItemKind`.
fn kind_label(kind: StdItemKind) -> &'static str {
    match kind {
        StdItemKind::Function => "fn",
        StdItemKind::Type => "type",
        StdItemKind::Trait => "trait",
        StdItemKind::Builtin => "builtin",
        StdItemKind::Const => "const",
    }
}

/// Sort weight so item tables list types first, then traits, then
/// functions, then macros, then constants - matches the progression
/// a reader scanning for "what's here" expects.
fn kind_rank(kind: StdItemKind) -> u8 {
    match kind {
        StdItemKind::Type => 0,
        StdItemKind::Trait => 1,
        StdItemKind::Function => 2,
        StdItemKind::Builtin => 3,
        StdItemKind::Const => 4,
    }
}

/// `toolchain/lints.md`, from the lint crate's day-one ID list and
/// `lint_explanation` entries.
fn lint_docs(docs: &Path) -> Outputs {
    vec![(
        docs.join("toolchain/lints.md"),
        render_lints_page(gossamer_lint::DAY_ONE_LINTS),
    )]
}

fn render_lints_page(ids: &[&str]) -> String {
    let mut out = String::new();
    writeln!(out, "<!-- generated by `cargo xtask docs-lints` -->").unwrap();
    writeln!(out, "# Lints").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "The Gossamer linter ships {n} day-one checks. Each has a short\n\
         identifier suitable for `#[lint(allow(...))]` and a long-form\n\
         explanation available via `gos lint --explain <id>`. This page\n\
         is auto-generated from `gossamer-lint`; hand edits are\n\
         overwritten on the next run of `cargo xtask docs-lints`.",
        n = ids.len()
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(out, "| Code | Identifier | Default |").unwrap();
    writeln!(out, "|------|------------|---------|").unwrap();
    for id in ids {
        let code = gossamer_lint::lint_code(id);
        let default = default_level_for(id);
        writeln!(out, "| `{code}` | [`{id}`](#{id}) | {default} |").unwrap();
    }
    writeln!(out).unwrap();
    for id in ids {
        writeln!(out, "## `{id}`").unwrap();
        writeln!(out).unwrap();
        match gossamer_lint::lint_explanation(id) {
            Some(explanation) => {
                for line in explanation.lines() {
                    writeln!(out, "{}", line.trim_start()).unwrap();
                }
            }
            None => {
                writeln!(out, "*No explanation registered.*").unwrap();
            }
        }
        writeln!(out).unwrap();
    }
    out
}

fn default_level_for(id: &str) -> &'static str {
    let registry = gossamer_lint::Registry::with_defaults();
    match registry.level(id) {
        gossamer_lint::Level::Deny => "deny",
        gossamer_lint::Level::Warn => "warn",
        gossamer_lint::Level::Allow => "allow",
    }
}

/// `toolchain/diagnostics.md`, from the registry `gos explain` reads, so
/// every code the compiler emits has its entry. Lint codes (`GL`) are on
/// `toolchain/lints.md`.
fn diagnostic_docs(docs: &Path) -> Outputs {
    vec![(
        docs.join("toolchain/diagnostics.md"),
        render_diagnostics_page(gossamer_diagnostics::code_registry::REGISTRY),
    )]
}

/// The compiler phase a code's prefix names, or `None` for a lint code.
fn diagnostic_phase(code: &str) -> Option<&'static str> {
    match code.get(..2)? {
        "GP" => Some("Parser"),
        "GR" => Some("Resolve"),
        "GT" => Some("Types"),
        "GM" => Some("Match exhaustiveness"),
        "GX" => Some("Runtime"),
        "GK" => Some("Package"),
        _ => None,
    }
}

/// The explanation's first sentence, the summary the index table shows.
fn diagnostic_summary(explanation: &str) -> String {
    let text = explanation.split_whitespace().collect::<Vec<_>>().join(" ");
    let end = text
        .match_indices(". ")
        .map(|(i, _)| i + 1)
        .find(|&i| !text[..i].ends_with("e.g.") && !text[..i].ends_with("i.e."))
        .unwrap_or(text.len());
    text[..end].to_string()
}

fn render_diagnostics_page(entries: &[(&str, &str)]) -> String {
    let mut out = String::new();
    writeln!(out, "<!-- generated by `cargo xtask docs-diagnostics` -->").unwrap();
    writeln!(out, "# Diagnostic codes").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Every compiler diagnostic carries a two-letter prefix plus\n\
         a four-digit number: `GP` for the parser / lexer, `GR` for\n\
         name resolution, `GT` for the type checker, `GM` for match\n\
         exhaustiveness, `GX` for runtime errors. Lints (`GL`) are\n\
         listed on [the lints page](lints.md). `gos explain <code>`\n\
         prints the same text. This page is generated from\n\
         `gossamer-diagnostics`' code registry by\n\
         `cargo xtask docs-diagnostics`; hand edits are overwritten."
    )
    .unwrap();
    writeln!(out).unwrap();
    let rows: Vec<(&str, &str, &str)> = entries
        .iter()
        .filter_map(|&(code, explanation)| {
            diagnostic_phase(code).map(|phase| (code, phase, explanation))
        })
        .collect();
    writeln!(out, "| Code | Phase | Summary |").unwrap();
    writeln!(out, "|------|-------|---------|").unwrap();
    for (code, phase, explanation) in &rows {
        let anchor = code.to_ascii_lowercase();
        // A `|` ends a table cell even inside a code span.
        let summary = diagnostic_summary(explanation).replace('|', "\\|");
        writeln!(out, "| [`{code}`](#{anchor}) | {phase} | {summary} |").unwrap();
    }
    writeln!(out).unwrap();
    for (code, phase, explanation) in &rows {
        let anchor = code.to_ascii_lowercase();
        writeln!(out, "## `{code}` <a id=\"{anchor}\"></a>").unwrap();
        writeln!(out).unwrap();
        writeln!(out, "**{phase}**").unwrap();
        writeln!(out).unwrap();
        writeln!(out, "{explanation}").unwrap();
        writeln!(out).unwrap();
    }
    out
}

/// Legacy module-level evidence across the toolchain's execution
/// paths. This does not imply that every item in the module is wired.
#[derive(Clone, Copy)]
struct StdlibSupport {
    path: &'static str,
    interp: Coverage,
    compiled: Coverage,
    tested: Coverage,
    notes: &'static str,
}

#[derive(Clone, Copy)]
#[allow(
    dead_code,
    reason = "Missing is used by the table only when a module regresses"
)]
enum Coverage {
    Full,
    Partial,
    Missing,
}

impl Coverage {
    fn label(self) -> &'static str {
        match self {
            Self::Full => "module-only",
            Self::Partial => "partial",
            Self::Missing => "none",
        }
    }
}

const STDLIB_SUPPORT: &[StdlibSupport] = &[
    item(
        "std::fmt",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "println, print, eprintln, eprint, format, and the Display and Debug traits.",
    ),
    item(
        "std::io",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "stdin, stdout, stderr, Reader and Writer, read_all, copy, pipes, and in-memory streams.",
    ),
    item(
        "std::os",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "family, arch, hostname.",
    ),
    item(
        "std::os::signal",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "on(signal), and Notifier wait, try_wait, and stop.",
    ),
    item(
        "std::strings",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "shell_split, shell_quote, shell_join, and the byte-offset searches byte_find, byte_rfind, byte_offset, char_index.",
    ),
    item(
        "std::strconv",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "parse_i64, parse_u64, parse_f64, parse_bool, radix parsing and formatting, quote, unquote.",
    ),
    item(
        "std::collections",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "Vec, Map, Set, Deque, Queue, Stack, heaps, and ordered maps/sets.",
    ),
    item(
        "std::net",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "TcpListener, TcpStream, UnixListener, UnixStream, UdpSocket (partial), and DNS lookups.",
    ),
    item(
        "std::http",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "HTTP/1.1 and HTTP/2 server and client, TLS, streaming responses, push, and trailers.",
    ),
    item(
        "std::encoding::json",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "encode, decode, parse, Value, pointer, and the streaming Decoder.",
    ),
    item(
        "std::encoding::base64",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "encode + decode.",
    ),
    item(
        "std::encoding::hex",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "encode + decode.",
    ),
    item(
        "std::encoding::binary",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "get_ and put_ for u8 to u64 in both byte orders, at offsets, and varints.",
    ),
    item(
        "std::sync",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "MutexCell, Mutex, RwLock, Once, WaitGroup, Barrier, Semaphore, atomics, and channels.",
    ),
    item(
        "std::time",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "now, sleep, Instant, Duration, Time with locations, formatting and parsing, Ticker, and a frozen test clock.",
    ),
    item(
        "std::panic",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "panic, which ends the goroutine it runs in.",
    ),
    item(
        "std::errors",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "new, newf, wrap, is, join.",
    ),
    item(
        "std::flag",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "Set with string, int, uint, float, bool, duration, and string_list flags, --help, and the equals form.",
    ),
    item(
        "std::path",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "join, split, parent, file_name, file_stem, extension, normalize, components, matches, glob, walk.",
    ),
    item(
        "std::fs",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "open, read, write, read_dir, walk_dir, create_dir_all, remove_dir_all, copy, rename, metadata, permissions, File, TempDir, TempFile.",
    ),
    item(
        "std::bytes",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "Buffer, Builder, index_of, split, replace.",
    ),
    item(
        "std::bufio",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "Reader, Writer, Scanner, read_lines.",
    ),
    item(
        "std::net::url",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "query_escape, query_unescape, path_escape, path_unescape.",
    ),
    item(
        "std::slog",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "info, warn, error, debug.",
    ),
    item(
        "std::context",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "Context::background, with_cancel, with_timeout, is_cancelled.",
    ),
    item(
        "std::crypto::rand",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "bytes.",
    ),
    item(
        "std::crypto::sha256",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "digest, hex.",
    ),
    item(
        "std::crypto::hmac",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "HMAC over SHA-256, SHA-384, SHA-512, SHA3-256, and SHA3-512, with constant-time verify_ functions.",
    ),
    item(
        "std::crypto::subtle",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "constant_time_eq.",
    ),
    item(
        "std::utf8",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "is_valid, rune_count, rune_len, decode_rune, decode_last_rune, append_rune.",
    ),
    item(
        "std::math::rand",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "Rng (SplitMix64), range, choose, shuffle, sample, weighted, normal.",
    ),
    item(
        "std::testing",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "check, check_eq, check_ok.",
    ),
    item(
        "std::runtime",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "max_procs, set_max_procs, backtrace, version, at_exit, set_panic_hook, collect_cycles, cohort_cancelled, Guard.",
    ),
    item(
        "std::tls",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "ServerConfig, backed by rustls.",
    ),
    item(
        "std::regex",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "compile, is_match, find, find_all, count, captures, captures_all, replace, replace_all, split.",
    ),
    item(
        "std::compress::gzip",
        Coverage::Full,
        Coverage::Full,
        Coverage::Full,
        "encode, decode, decode_limited.",
    ),
];

const fn item(
    path: &'static str,
    interp: Coverage,
    compiled: Coverage,
    tested: Coverage,
    notes: &'static str,
) -> StdlibSupport {
    StdlibSupport {
        path,
        interp,
        compiled,
        tested,
        notes,
    }
}

/// `stdlib_coverage.md`, from the complete manifest augmented with the
/// legacy module-level evidence table.
fn stdlib_coverage(docs: &Path) -> Outputs {
    vec![(
        docs.join("stdlib_coverage.md"),
        render_stdlib_coverage_page(STDLIB_SUPPORT),
    )]
}

fn render_stdlib_coverage_page(items: &[StdlibSupport]) -> String {
    let mut out = String::new();
    writeln!(out, "<!-- generated by `cargo xtask stdlib-coverage` -->").unwrap();
    writeln!(out, "# Stdlib coverage matrix").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Auto-generated. Do not hand-edit. Re-run `cargo xtask\n\
         stdlib-coverage` after changing the manifest or support evidence."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "The module table includes every manifest module. `module-only` means\n\
         legacy evidence exists for at least one item; it is not proof that\n\
         every declared item works. `partial` records a known partial surface,\n\
         and `none` means no evidence record exists. The item inventory is the\n\
         compatibility-audit queue and intentionally makes missing item-level\n\
         evidence visible.\n"
    )
    .unwrap();
    writeln!(
        out,
        "| Module | Lifecycle | Items | Interp evidence | Compiled evidence | Test evidence | Notes |"
    )
    .unwrap();
    writeln!(
        out,
        "|--------|-----------|------:|-----------------|-------------------|---------------|-------|"
    )
    .unwrap();
    for module in gossamer_std::manifest::ALL_MODULES
        .iter()
        .filter(|module| !module.is_retired())
    {
        let status = gossamer_std::manifest::feature_status::lookup(module.path)
            .map_or("experimental", |entry| entry.status.tag());
        if let Some(entry) = items.iter().find(|entry| entry.path == module.path) {
            writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} |",
                module.path,
                status,
                module.public_items().count(),
                entry.interp.label(),
                entry.compiled.label(),
                entry.tested.label(),
                entry.notes,
            )
            .unwrap();
        } else {
            writeln!(
                out,
                "| `{}` | {} | {} | none | none | none | No module-level evidence record. |",
                module.path,
                status,
                module.public_items().count(),
            )
            .unwrap();
        }
    }
    render_declared_item_inventory(&mut out);
    writeln!(out).unwrap();
    writeln!(out, "## How to regenerate this page").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "```sh\ncargo xtask stdlib-coverage\n```").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "## How to interpret the columns").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "- `module-only` is legacy evidence that at least one item has the\n\
         corresponding implementation or test path. It must not be used as a\n\
         complete-module claim.\n\n\
         - `partial` records an explicitly incomplete implementation.\n\n\
         - `none` records missing module-level evidence, not proof that the\n\
         implementation is absent.\n\n\
         - Stable promotion requires item-level executable evidence keyed by\n\
         canonical item path; this page does not infer evidence from source-text\n\
         matches."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(out, "## Cross-references").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "- [`stdlib.md`](stdlib.md) - module index with summaries.\n\
         - [`method_support.md`](method_support.md) - per-method\n\
           reference for shipped types."
    )
    .unwrap();
    out
}

fn render_declared_item_inventory(out: &mut String) {
    writeln!(out).unwrap();
    writeln!(out, "## Declared item inventory").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Every public manifest item appears below. An item whose row names a\n\
         program is exercised by it on every tier and every host in the CI\n\
         matrix. `not item-audited` is a deliberate non-claim: no executable\n\
         evidence is linked to that canonical item path yet."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(out, "| Item | Kind | Lifecycle | Evidence |").unwrap();
    writeln!(out, "|------|------|-----------|----------|").unwrap();
    for record in gossamer_std::registry::item_records() {
        let evidence =
            gossamer_std::manifest::feature_status::item_evidence(&record.path, record.status);
        let cited = if evidence.positive_tests.is_empty() {
            "not item-audited".to_string()
        } else {
            evidence
                .positive_tests
                .iter()
                .map(|test| format!("`{test}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        writeln!(
            out,
            "| `{}` | {:?} | {} | {} |",
            record.path,
            record.kind,
            record.status.tag(),
            cited,
        )
        .unwrap();
    }
}

/// Start marker for the generated `ITEM_FIXTURES` table.
const ITEM_FIXTURES_BEGIN: &str = "// BEGIN generated by `cargo xtask item-fixtures`";
/// End marker for the generated `ITEM_FIXTURES` table.
const ITEM_FIXTURES_END: &str = "// END generated by `cargo xtask item-fixtures`";

/// Start marker for the generated `CALLED_ITEMS` table.
const CALLED_ITEMS_BEGIN: &str = "// BEGIN generated called items by `cargo xtask item-fixtures`";
/// End marker for the generated `CALLED_ITEMS` table.
const CALLED_ITEMS_END: &str = "// END generated called items by `cargo xtask item-fixtures`";

/// `current` with the text between `begin` and `end` (markers included)
/// replaced by `table`.
fn splice_table(current: &str, begin: &str, end: &str, table: &str) -> Result<String> {
    let start = current
        .find(begin)
        .with_context(|| format!("{begin} not found"))?;
    let stop = current
        .find(end)
        .with_context(|| format!("{end} not found"))?
        + end.len();
    Ok(format!(
        "{}{}{}",
        &current[..start],
        table.trim_start_matches("    "),
        &current[stop..]
    ))
}

/// Regenerates the `ITEM_FIXTURES` ledger from the fixture corpus.
///
/// The ledger says which program exercises a module and is registered in
/// the tier-parity suite, so the module carries that fixture's evidence
/// across every tier and host. Both halves are derivable: the SPECS list
/// names the registered fixtures, and a fixture's own `use std::...`
/// lines name the modules it exercises. Hand-maintaining it produced two
/// entries for 114 modules.
fn regenerate_item_fixtures(check: bool) -> Result<()> {
    let root = locate_workspace_root()?;
    let harness = fs::read_to_string(root.join("crates/gossamer-cli/tests/tier_parity/harness.rs"))
        .context("reading the tier-parity harness")?;

    // `spec("path")` names a registered fixture. A row carrying
    // `skip_all` opts out of the walk entirely and proves nothing.
    let mut registered: Vec<String> = Vec::new();
    for (index, _) in harness.match_indices("spec(\"") {
        let rest = &harness[index + "spec(\"".len()..];
        let Some(end) = rest.find('"') else { continue };
        let path = &rest[..end];
        let preceding = &harness[index.saturating_sub(400)..index];
        if preceding.contains("skip_all: Some(") {
            continue;
        }
        registered.push(path.to_string());
    }
    // Dedicated fixtures run on every tier through their own tests (they need
    // a server or concurrent clients the SPECS walk does not drive), so they
    // are evidence on the same terms.
    if let Some(start) = harness.find("const DEDICATED_FEATURE_TESTING_EXAMPLES") {
        let list = &harness[start..];
        let list = &list[..list.find("];").unwrap_or(list.len())];
        for line in list.lines() {
            let Some(rest) = line.trim().strip_prefix('"') else {
                continue;
            };
            let Some(end) = rest.find('"') else { continue };
            registered.push(format!("feature-testing-examples/{}", &rest[..end]));
        }
    }
    registered.sort();
    registered.dedup();

    let mut by_module: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut called: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    // A construct no line scan can name uniquely earns its evidence from the
    // one fixture written to exercise it, named in the ledger's pinned table
    // rather than matched by a pattern that would also match something else.
    // Without these the regenerated table drops them, and the item reads as
    // unproven even though a fixture proves it on every tier.
    for (item, fixture) in gossamer_std::manifest::feature_status::PINNED_FIXTURES {
        by_module
            .entry((*item).to_string())
            .or_default()
            .push((*fixture).to_string());
    }
    for fixture in &registered {
        let Ok(source) = fs::read_to_string(root.join(fixture)) else {
            continue;
        };
        for module in gossamer_std::manifest::feature_status::stdlib_modules_used(&source) {
            by_module.entry(module).or_default().push(fixture.clone());
        }
        for feature in gossamer_std::manifest::feature_status::lang_features_used(&source) {
            by_module.entry(feature).or_default().push(fixture.clone());
        }
        called.extend(gossamer_std::manifest::feature_status::stdlib_items_used(
            &source,
        ));
    }
    for fixtures in by_module.values_mut() {
        fixtures.sort();
        fixtures.dedup();
    }

    let mut table = String::new();
    table.push_str(ITEM_FIXTURES_BEGIN);
    table.push('\n');
    for (module, fixtures) in &by_module {
        table.push_str(&format!("    (\n        \"{module}\",\n        &[\n"));
        for fixture in fixtures {
            table.push_str(&format!("            \"{fixture}\",\n"));
        }
        table.push_str("        ],\n    ),\n");
    }
    table.push_str("    ");
    table.push_str(ITEM_FIXTURES_END);

    let mut called_table = String::new();
    called_table.push_str(CALLED_ITEMS_BEGIN);
    called_table.push('\n');
    for item in &called {
        called_table.push_str(&format!("    \"{item}\",\n"));
    }
    called_table.push_str("    ");
    called_table.push_str(CALLED_ITEMS_END);

    let target = root.join("crates/gossamer-std/src/manifest/feature_status.rs");
    let current = fs::read_to_string(&target).context("reading feature_status.rs")?;
    let rebuilt = splice_table(&current, ITEM_FIXTURES_BEGIN, ITEM_FIXTURES_END, &table)?;
    let rebuilt = splice_table(
        &rebuilt,
        CALLED_ITEMS_BEGIN,
        CALLED_ITEMS_END,
        &called_table,
    )?;

    // Compared after formatting, not before: `cargo fmt` rewraps the
    // generated table, so an unformatted comparison reports drift on a
    // table that is already current.
    let formatted = rustfmt(&rebuilt)?;
    if check {
        if formatted == current {
            println!(
                "xtask: ITEM_FIXTURES is in sync ({} modules)",
                by_module.len()
            );
            return Ok(());
        }
        anyhow::bail!("ITEM_FIXTURES is stale; run `cargo xtask item-fixtures`");
    }
    fs::write(&target, formatted).context("writing feature_status.rs")?;
    println!(
        "xtask: wrote ITEM_FIXTURES for {} modules from {} registered fixtures",
        by_module.len(),
        registered.len()
    );
    Ok(())
}

/// Formats Rust source through `rustfmt`, so generated output matches
/// what `cargo fmt` would leave behind.
fn rustfmt(source: &str) -> Result<String> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let mut child = Command::new("rustfmt")
        .args(["--edition", "2024", "--emit", "stdout", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning rustfmt")?;
    child
        .stdin
        .take()
        .context("rustfmt stdin")?
        .write_all(source.as_bytes())
        .context("writing to rustfmt")?;
    let out = child.wait_with_output().context("waiting for rustfmt")?;
    anyhow::ensure!(
        out.status.success(),
        "rustfmt failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).context("rustfmt output is not UTF-8")
}

#[cfg(test)]
mod diagnostic_page_tests {
    use super::{diagnostic_phase, diagnostic_summary, render_diagnostics_page};

    #[test]
    fn page_has_an_entry_for_every_compiler_code() {
        let registry = gossamer_diagnostics::code_registry::REGISTRY;
        let page = render_diagnostics_page(registry);
        for (code, _) in registry {
            let heading = format!("## `{code}` ");
            let expected = usize::from(diagnostic_phase(code).is_some());
            assert_eq!(page.matches(&heading).count(), expected, "{code}");
        }
    }

    #[test]
    fn summary_stops_at_the_first_sentence() {
        assert_eq!(
            diagnostic_summary("A `use` is unused.\n   Remove it. Or not."),
            "A `use` is unused."
        );
        assert_eq!(
            diagnostic_summary("Prefix, e.g. `_x`. Then"),
            "Prefix, e.g. `_x`."
        );
    }
}
