//! Compiled-tier coverage gate for the stdlib free-function surface.
//!
//! A stdlib function is bound in the bytecode VM (place 1: the interp
//! builtin registry) AND lowered by the compiled tiers (place 5: a MIR
//! dispatch arm). When the second is missing a program calls the
//! function fine under `gos` but fails `gos build` with
//! `opt: use of undefined value '@module::fn'`. Nothing used to
//! cross-check the two, so the drift accumulated silently.
//!
//! This test makes the compiled free-function dispatch *enumerable* and
//! asserts every advertised free function (`STDLIB_QUALIFIED`, which the
//! `resolver_stdlib_table_matches_runtime` test keeps equal to the
//! interp registry) is reachable by the compiled tier - either through a
//! MIR dispatch arm (the enumerable `::`-keyed match patterns in
//! `stdlib_free.rs` / `intrinsic.rs` / `expr_call.rs`) or through one of
//! the closed, documented non-pattern mechanisms below.
//!
//! Adding a VM builtin without wiring its compiled lowering makes this
//! test fail with the exact function name.

#![allow(missing_docs)]

use std::collections::BTreeSet;
use std::path::PathBuf;

/// The MIR dispatch files, and module directories, whose `match` arms key
/// on the joined stdlib path. Their string-literal patterns are the
/// enumerable set of compiled-lowerable free-function paths.
const DISPATCH_SOURCES: &[&str] = &[
    "crates/gossamer-mir/src/lower/builder/stdlib_free.rs",
    "crates/gossamer-mir/src/lower/builder/stdlib_free",
    "crates/gossamer-mir/src/lower/builder/intrinsic.rs",
    "crates/gossamer-mir/src/lower/builder/intrinsic",
    "crates/gossamer-mir/src/lower/builder/expr_call.rs",
];

/// Free functions the compiled tier reaches through a mechanism other
/// than a `::`-keyed dispatch arm. This is a closed, mechanism-annotated
/// list, not a dumping ground: every entry is a real function lowered by
/// a named compiled path (verified to build + run). A *new* VM-only
/// function must not be added here to silence the gate - wire its MIR
/// dispatch instead.
const COMPILED_VIA_SPECIAL_MECHANISM: &[&str] = &[
    // `render` is rewritten in HIR (`template_render`) to encode its data at
    // the call and hand the JSON to a wrapper over the template registry.
    "html::template::render",
    "text::template::render",
    // `check_eq` and `check_ok` are rewritten in HIR so each operand is
    // compared and rendered by its own type before an internal leaf records
    // the outcome.
    "testing::check_eq",
    "testing::check_ok",
    // Directory walks and process runs answer real structs, so their spellings
    // are rewritten to injected Gossamer wrappers (`stdlib_wrappers.rs`) that
    // fold the `__gos_*_raw` leaf each tier implements, rather than matching a
    // per-function dispatch pattern.
    "fs::read_dir",
    "fs::walk_dir",
    "path::walk",
    "process::pipeline_run",
    "process::run",
    "process::run_in",
    // `spawn_piped` builds a `process::Command` with every stream piped, in
    // the injected wrapper source, over the `gos_rt_command_*` entries every
    // tier calls as foreign functions.
    "process::spawn_piped",
    // The middleware wrappers are lowered by `lower_middleware_kind`
    // (`stdlib_free.rs`), which binds the inner handler's serve address into a
    // `GosMiddleware` handle from a name-to-kind table rather than matching a
    // per-function dispatch pattern.
    "http::middleware::basic_auth",
    "http::middleware::bearer_auth",
    "http::middleware::body_limit",
    "http::middleware::cache_control",
    "http::middleware::compress_gzip",
    "http::middleware::cors",
    "http::middleware::etag",
    "http::middleware::hsts",
    "http::middleware::logger",
    "http::middleware::rate_limit",
    "http::middleware::recoverer",
    "http::middleware::request_id",
    "http::middleware::safe_defaults",
    "http::middleware::security_headers",
    "http::middleware::timeout",
    "middleware::basic_auth",
    "middleware::bearer_auth",
    "middleware::body_limit",
    "middleware::cache_control",
    "middleware::compress_gzip",
    "middleware::cors",
    "middleware::etag",
    "middleware::hsts",
    "middleware::logger",
    "middleware::rate_limit",
    "middleware::recoverer",
    "middleware::request_id",
    "middleware::safe_defaults",
    "middleware::security_headers",
    "middleware::timeout",
    // `lower_json_free_call` recognises the whole `json` / `encoding::json`
    // module by its segment chain (not per-function string patterns).
    "encoding::json::as_array",
    "encoding::json::as_bool",
    "encoding::json::as_f64",
    "encoding::json::as_i64",
    "encoding::json::as_str",
    "encoding::json::as_u64",
    "encoding::json::at",
    "encoding::json::encode",
    "encoding::json::encode_pretty",
    "encoding::json::get",
    "encoding::json::is_null",
    "encoding::json::keys",
    "encoding::json::len",
    "encoding::json::parse",
    "encoding::json::is_valid",
    "encoding::json::pointer",
    "encoding::json::set",
    "encoding::json::set_max_depth",
    "encoding::json::set_max_size",
    "json::as_array",
    "json::as_bool",
    "json::as_f64",
    "json::as_i64",
    "json::as_str",
    "json::as_u64",
    "json::at",
    "json::encode",
    "json::get",
    "json::is_null",
    "json::is_valid",
    "json::keys",
    "json::len",
    "json::parse",
    "json::pointer",
    "json::set",
    "json::set_max_depth",
    "json::set_max_size",
    // Autoderive-injected real Gossamer wrappers (compile to defined
    // functions; they fold the `__gos_*_raw` leaf intrinsics into structs).
    "archive::tar::read",
    "archive::tar::read_limited",
    "archive::zip::read",
    "archive::zip::read_limited",
    "tar::read_limited",
    "zip::read_limited",
    "crypto::x509::parse_pem",
    "crypto::x509::verify_server_certificate_with_crls",
    "encoding::pem::decode",
    "encoding::pem::decode_all",
    "encoding::pem::encode",
    "fs::metadata",
    // `FS_TEMP_DIR_WRAPPERS` carries the `parent` default into the
    // `__gos_fs_temp_dir_raw` and `__gos_fs_temp_file_raw` leaves.
    "fs::temp_dir",
    "fs::temp_file",
    // `JSON_ENTRIES_WRAPPERS` walks an object through `json::keys` / `get`.
    "encoding::json::entries",
    "json::entries",
    // `rewrite_serde_generic_calls` turns `json::from_value::<T>` into the
    // call's own stub, whose body the HIR serde pass writes.
    "encoding::json::decode",
    "encoding::json::from_value",
    "json::decode",
    "json::from_value",
    // The same rewrite turns `yaml::decode::<T>` / `toml::decode::<T>` into
    // the call's own stub.
    "encoding::toml::decode",
    "encoding::yaml::decode",
    "toml::decode",
    "yaml::decode",
    // The HIR render pass writes `json::to_value(v)` as `json::parse` of
    // the text the generated walk writes.
    "encoding::json::to_value",
    "json::to_value",
    // The HIR carrier pass writes these as a `match` on the receiver.
    "option::is_none_or",
    "option::is_some_and",
    "option::map_or",
    "option::map_or_else",
    "result::is_err_and",
    "result::is_ok_and",
    "result::map_or",
    "result::map_or_else",
    // Civil-time wrappers carry the source-visible Location struct's compact
    // specification string into the scalar runtime leaves below.
    "time::add_date",
    "time::format_in",
    // `flag::define` expansion consumes these declarative builders
    // (`lower_flag_define`); they are only meaningful inside it.
    "flag::bool",
    "flag::int",
    "flag::parse",
    "flag::string",
    // Buffered std streams - lowered as fd-tagged stream handles.
    "io::stderr",
    "io::stdin",
    "io::stdout",
    // Process-control statements lowered directly to runtime calls.
    "process::abort",
    "process::exit",
    "process::id",
    // A `duplicate_keys:` argument rewrites `parse` to this leaf
    // (`rewrite_duplicate_keys` in `parse_rewrites.rs`), and the TLS server
    // call is rewritten onto its handler-taking leaf (`rewrite_serve_tls_config`).
    "encoding::json::__parse_with",
    "http::serve_tls_config",
    "json::__parse_with",
    // Channel construction destructured at the binding site.
    "channel::new",
    "channel::unbounded",
    "std::sync::channel",
    "std::sync::channel_unbounded",
    "sync::channel",
    "sync::channel_unbounded",
];

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

/// Pulls every path-shaped string literal (`"a::b::c"`, lowercase head,
/// no `gos_rt_` / `__gos` prefix) out of a dispatch source file. These
/// are the match-arm patterns that route a joined path to its runtime
/// symbol; runtime symbols (`gos_rt_*`) carry no `::` and are excluded
/// by construction.
fn dispatch_paths(src: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (i, piece) in src.split('"').enumerate() {
        // Odd indices are the contents of a string literal.
        if i % 2 == 0 {
            continue;
        }
        if !piece.contains("::") {
            continue;
        }
        if piece.starts_with("gos_rt") || piece.starts_with("__gos") {
            continue;
        }
        let mut chars = piece.chars();
        let first_ok = chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
        let rest_ok = piece
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':');
        if first_ok && rest_ok {
            out.insert(piece.to_string());
        }
    }
    out
}

/// A `STDLIB_QUALIFIED` entry is a free function when none of its
/// segments names a type. Nominal standard-library types start uppercase;
/// primitive integer types use Rust's lowercase names and must be recognised
/// explicitly. Methods are dispatched separately.
fn is_free_function(path: &str) -> bool {
    const PRIMITIVE_TYPES: &[&str] = &[
        "i8", "i16", "i32", "i64", "isize", "u8", "u16", "u32", "u64", "usize",
    ];

    !path.split("::").any(|seg| {
        seg.chars().next().is_some_and(char::is_uppercase) || PRIMITIVE_TYPES.contains(&seg)
    })
}

/// The `(module, item)` pairs of the parser's `MANGLED_STDLIB_NAMES` table.
/// A call spelled that way is rewritten to an injected Gossamer wrapper,
/// which every tier compiles as ordinary source over its runtime leaves.
fn mangled_wrapper_pairs(root: &std::path::Path) -> BTreeSet<(String, String)> {
    let rel = "crates/gossamer-parse/src/autoderive/parse_rewrites.rs";
    let text = source_texts(root, rel).concat();
    let start = text
        .find("const MANGLED_STDLIB_NAMES")
        .unwrap_or_else(|| panic!("{rel} no longer declares MANGLED_STDLIB_NAMES"));
    let table = &text[start
        ..text[start..]
            .find("];")
            .map_or(text.len(), |end| start + end)];
    // A row may span several lines once rustfmt wraps it, so each row is
    // read from its opening parenthesis to its closing one.
    table
        .split('(')
        .skip(1)
        .filter_map(|row| {
            let row = &row[..row.find(')')?];
            let mut cells = row.split('"').skip(1).step_by(2);
            let module = cells.next()?;
            let item = cells.next()?;
            Some((module.to_string(), item.to_string()))
        })
        .collect()
}

/// Whether a stdlib path's last two segments name a mangled wrapper.
fn has_wrapper(path: &str, wrappers: &BTreeSet<(String, String)>) -> bool {
    let mut segments = path.rsplit("::");
    match (segments.next(), segments.next()) {
        (Some(item), Some(module)) => wrappers.contains(&(module.to_string(), item.to_string())),
        _ => false,
    }
}

/// Whether a stdlib path reaches a compiled-tier dispatch arm, directly or
/// through the canonical spelling its call site folds to.
fn has_compiled_dispatch(path: &str, reachable: &BTreeSet<String>) -> bool {
    reachable.contains(path)
        // A leaf-module spelling (`gzip::encode`, the shape `use
        // std::compress::gzip` puts in scope) folds to its canonical path in
        // `lower_stdlib_free_call` before the dispatch arms are consulted, so
        // the canonical arm covers both.
        || gossamer_resolve::canonical_stdlib_path(path)
            .is_some_and(|canonical| reachable.contains(canonical))
}

/// The text of every `.rs` file a dispatch source names: the file itself, or
/// each file under it when it is a module directory.
fn source_texts(root: &std::path::Path, rel: &str) -> Vec<String> {
    let path = root.join(rel);
    if path.is_file() {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        return vec![text];
    }
    let mut texts = Vec::new();
    let mut pending = vec![path];
    while let Some(dir) = pending.pop() {
        let entries =
            std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
        for entry in entries {
            let entry = entry.expect("a directory entry").path();
            if entry.is_dir() {
                pending.push(entry);
            } else if entry.extension().and_then(|e| e.to_str()) == Some("rs") {
                texts.push(
                    std::fs::read_to_string(&entry)
                        .unwrap_or_else(|e| panic!("read {}: {e}", entry.display())),
                );
            }
        }
    }
    texts
}

#[test]
fn stdlib_compiled_coverage() {
    let root = workspace_root();
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    for rel in DISPATCH_SOURCES {
        for src in source_texts(&root, rel) {
            reachable.extend(dispatch_paths(&src));
        }
    }
    for entry in COMPILED_VIA_SPECIAL_MECHANISM {
        reachable.insert((*entry).to_string());
    }
    let wrappers = mangled_wrapper_pairs(&root);

    let vm_only: Vec<&str> = gossamer_resolve::STDLIB_QUALIFIED
        .iter()
        .copied()
        .filter(|p| is_free_function(p))
        .filter(|p| !has_compiled_dispatch(p, &reachable) && !has_wrapper(p, &wrappers))
        .collect();

    assert!(
        vm_only.is_empty(),
        "{n} stdlib free function(s) are bound in the interp (VM) but have no \
         compiled-tier dispatch - they pass `gos` and fail `gos build` with \
         `opt: use of undefined value`.\nWire a MIR dispatch arm in \
         crates/gossamer-mir/src/lower/builder/stdlib_free.rs (and the rt! \
         registry + gos_rt_* shim), or - if the function is \
         reached through a non-pattern mechanism - document it in \
         COMPILED_VIA_SPECIAL_MECHANISM:\n  {vm_only:#?}",
        n = vm_only.len()
    );

    // Guard against the allowlist rotting: an entry that is neither a
    // live free function nor actually special is dead weight that would
    // mask a future regression.
    let live_free: BTreeSet<&str> = gossamer_resolve::STDLIB_QUALIFIED
        .iter()
        .copied()
        .filter(|p| is_free_function(p))
        .collect();
    let stale: Vec<&&str> = COMPILED_VIA_SPECIAL_MECHANISM
        .iter()
        .filter(|p| !live_free.contains(**p))
        .collect();
    assert!(
        stale.is_empty(),
        "COMPILED_VIA_SPECIAL_MECHANISM entries no longer advertised as free \
         functions (remove them): {stale:#?}"
    );
}
