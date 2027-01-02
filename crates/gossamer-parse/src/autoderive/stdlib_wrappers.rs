/// `true` when `source` mentions the module path `marker` (`"sql::"`,
/// `"pem::"`), rather than merely containing those characters inside a
/// longer name.
///
/// The wrappers a marker pulls in declare top-level items, so a spurious
/// match injects names that collide with the program's own: without the
/// boundary check, a package called `psql` or `mysql` drags in the
/// `std::database::sql` wrappers and their `Null` / `Int` / `Text` variants.
fn mentions_path(source: &str, marker: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = source[from..].find(marker) {
        let at = from + offset;
        let preceded_by_name = source[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if !preceded_by_name {
            return true;
        }
        from = at + marker.len();
    }
    false
}

/// `true` when `source` names `module::item`, in either spelling that binds
/// it: the qualified path, or a braced import (`use std::sync::{shield}`)
/// whose entry brings the bare name into scope.
fn mentions_module_item(source: &str, module: &str, item: &str) -> bool {
    mentions_path(source, &format!("{module}::{item}"))
        || (mentions_path(source, &format!("{module}::{{")) && source.contains(item))
}

/// Gossamer source the stdlib-wrapper pass would inject for `source`.
/// Exposed so a gate can pin the constants these wrappers spell out
/// against the Rust values they mirror.
#[must_use]
pub fn stdlib_wrapper_source(source: &str) -> String {
    synthesize_stdlib_wrappers(source, clean_parse(source).as_ref())
}

/// The tree of `source`, or `None` when it does not parse cleanly: a tree
/// built through error recovery carries placeholder names and dropped
/// items, so nothing is synthesized from it.
fn clean_parse(source: &str) -> Option<SourceFile> {
    clean_parse_with_tokens(source).0
}

/// [`clean_parse`] that also answers the significant tokens of `source`.
pub(super) fn clean_parse_with_tokens(
    source: &str,
) -> (Option<SourceFile>, Vec<gossamer_lex::Token>) {
    let mut probe = SourceMap::new();
    let file = probe.add_file("<autoderive-probe>", String::new());
    let (parsed, diags, tokens) = crate::parse_source_file_with_tokens(source, file);
    (diags.is_empty().then_some(parsed), tokens)
}

/// What a program reached through `use std::...`: the stdlib modules in
/// scope, and the wrapper names its item imports bind.
struct StdImports {
    /// Binding name to the stdlib module it reaches.
    modules: std::collections::HashMap<String, String>,
    wrapper_names: std::collections::HashSet<String>,
}

fn imported_std(parsed: &SourceFile) -> StdImports {
    // The rewrite decides which wrapper names the program's paths become, so
    // the names it produces are the ones whose wrappers are needed: a bare
    // import, a module alias, and a qualified path all reach them the same way.
    StdImports {
        modules: stdlib_modules_in_scope(parsed),
        wrapper_names: stdlib_wrapper_names(parsed),
    }
}

/// The mangled names a wrapper source declares, each a `fn`, `struct`, or `enum` the
/// rewrite of an item import can name.
fn declared_wrapper_names(wrappers: &str) -> impl Iterator<Item = &str> {
    wrappers.lines().filter_map(|line| {
        let line = line.trim_start();
        let rest = ["fn ", "struct ", "enum "]
            .iter()
            .find_map(|keyword| line.strip_prefix(keyword))?;
        let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
        Some(&rest[..end]).filter(|name| name.starts_with("__gos_"))
    })
}

/// `parsed` is the clean tree of `source`, or `None` when it did not parse
/// cleanly; a tree built by error recovery answers for no import, and the
/// parse diagnostics are that program's report.
/// Wrapper sets injected when the program imports one of their names, or
/// names one of the listed items of the std module they belong to.
const MODULE_ITEM_WRAPPERS: &[(&str, &[&str], &str)] = &[
    ("time", &["after"], TIME_TIMER_WRAPPERS),
    (
        "image",
        &["decode", "set_max_pixels", "Image", "Rgba"],
        IMAGE_WRAPPERS,
    ),
    ("netip", &["Prefix"], NETIP_PREFIX_WRAPPERS),
    (
        "mail",
        &["parse_address", "parse_address_list", "Address"],
        MAIL_WRAPPERS,
    ),
    ("json", &["Decoder"], JSON_DECODER_WRAPPERS),
    ("json", &["entries"], JSON_ENTRIES_WRAPPERS),
    ("tls", &["ServerConfig"], TLS_SERVER_CONFIG_WRAPPERS),
    (
        "net",
        &[
            "lookup_mx",
            "lookup_txt",
            "lookup_srv",
            "lookup_cname",
            "lookup_addr",
            "Mx",
            "Srv",
        ],
        NET_DNS_WRAPPERS,
    ),
    (
        "fs",
        &["chown", "disk_space", "DiskSpace"],
        FS_ADMIN_WRAPPERS,
    ),
    ("sync", &["shield"], SYNC_SHIELD_WRAPPERS),
    ("sync", &["with_timeout"], SYNC_TIMEOUT_WRAPPERS),
    ("time", &["Ticker"], TIME_TICKER_WRAPPERS),
    ("sync", &["Semaphore"], SYNC_SEMAPHORE_WRAPPERS),
    ("sync", &["Pool"], SYNC_POOL_WRAPPERS),
    ("sync", &["Map"], SYNC_MAP_WRAPPERS),
];

/// The `http` structs a program builds as values: `Http2Config` and the
/// `Panic` an `on_panic` hook reads.
fn http_value_wrappers(source: &str, out: &mut String) {
    if source.contains("Http2Config") {
        out.push_str(HTTP2_CONFIG_WRAPPERS);
    }
    if source.contains("on_panic") || source.contains("http::Panic") {
        out.push_str(HTTP_PANIC_WRAPPERS);
    }
}

/// The key agreement and key encapsulation wrappers the source reaches.
/// Both answer the same `SharedSecret`, so its definition comes in once for
/// any of them.
fn key_exchange_wrappers(
    source: &str,
    from_std: &impl Fn(&str) -> bool,
    item_imported: &impl Fn(&str) -> bool,
    out: &mut String,
) {
    let wants_ecdh = item_imported(ECDH_WRAPPERS)
        || ([
            "x25519_keypair",
            "x25519",
            "p256_keypair",
            "p256",
            "p384_keypair",
            "p384",
        ]
        .iter()
        .any(|item| mentions_module_item(source, "ecdh", item))
            && from_std("ecdh"));
    let wants_mlkem = item_imported(MLKEM_WRAPPERS)
        || ([
            "keypair_768",
            "encapsulate_768",
            "decapsulate_768",
            "keypair_1024",
            "encapsulate_1024",
            "decapsulate_1024",
        ]
        .iter()
        .any(|item| mentions_module_item(source, "mlkem", item))
            && from_std("mlkem"));
    let wants_xwing = item_imported(XWING_WRAPPERS)
        || (["keypair", "encapsulate", "decapsulate"]
            .iter()
            .any(|item| mentions_module_item(source, "xwing", item))
            && from_std("xwing"));
    if wants_ecdh || wants_mlkem || wants_xwing || item_imported(SHARED_SECRET_WRAPPERS) {
        out.push_str(SHARED_SECRET_WRAPPERS);
    }
    if wants_ecdh {
        out.push_str(ECDH_WRAPPERS);
    }
    if wants_mlkem {
        out.push_str(MLKEM_WRAPPERS);
    }
    if wants_xwing {
        out.push_str(XWING_WRAPPERS);
    }
}

/// What `==` on a list, a map, or a tuple calls when its elements hold a map
/// or a set:
/// the runtime compares such an element by the word that stands for it, and
/// these compare it with the element type's own `==`.
const CONTENT_EQ_HELPERS: &str = r"
fn __gos_seq_eq<T>(a: [T], b: [T]) -> bool {
    if a.len() != b.len() { return false }
    for i in 0..a.len() {
        if a[i] != b[i] { return false }
    }
    true
}

fn __gos_map_eq<K, V>(a: collections::Map<K, V>, b: collections::Map<K, V>) -> bool {
    if a.len() != b.len() { return false }
    for (k, v) in a {
        if !b.contains_key(k) { return false }
        if v != b[k] { return false }
    }
    true
}

fn __gos_tuple2_eq<A, B>(a: (A, B), b: (A, B)) -> bool {
    a.0 == b.0 && a.1 == b.1
}

fn __gos_tuple3_eq<A, B, C>(a: (A, B, C), b: (A, B, C)) -> bool {
    a.0 == b.0 && a.1 == b.1 && a.2 == b.2
}

fn __gos_tuple4_eq<A, B, C, D>(a: (A, B, C, D), b: (A, B, C, D)) -> bool {
    a.0 == b.0 && a.1 == b.1 && a.2 == b.2 && a.3 == b.3
}

fn __gos_tuple5_eq<A, B, C, D, E>(a: (A, B, C, D, E), b: (A, B, C, D, E)) -> bool {
    a.0 == b.0 && a.1 == b.1 && a.2 == b.2 && a.3 == b.3 && a.4 == b.4
}

fn __gos_tuple6_eq<A, B, C, D, E, F>(a: (A, B, C, D, E, F), b: (A, B, C, D, E, F)) -> bool {
    a.0 == b.0 && a.1 == b.1 && a.2 == b.2 && a.3 == b.3 && a.4 == b.4 && a.5 == b.5
}
";

fn synthesize_stdlib_wrappers(source: &str, parsed: Option<&SourceFile>) -> String {
    // A wrapper set declares top-level items, so it is injected only for a
    // module the source reached through `use std::...`: a project with its
    // own `sql` module keeps its own `Value` and its own `Int`.
    let imported = parsed.map(imported_std);
    let from_std = |module: &str| {
        imported.as_ref().is_none_or(|found| {
            // The module itself was imported, or it is reached through one
            // that was: `use std::archive` then `archive::tar::read`.
            found.modules.values().any(|reached| reached == module)
                || found
                    .modules
                    .keys()
                    .any(|outer| mentions_path(source, &format!("{outer}::{module}::")))
        })
    };
    // An item import (`use std::fs::{read_dir}`) rewrites the bare name to the
    // wrapper it reaches, so that wrapper set is injected whatever the source
    // text spells.
    let item_imported = |wrappers: &str| {
        imported.as_ref().is_some_and(|found| {
            declared_wrapper_names(wrappers).any(|name| found.wrapper_names.contains(name))
        })
    };

    let mut stdlib_wrappers = String::from(CONTENT_EQ_HELPERS);
    let by_path = |modules: &[(&str, &str)], out: &mut String| {
        for (module, wrappers) in modules {
            if (mentions_path(source, &format!("{module}::")) && from_std(module))
                || item_imported(wrappers)
            {
                out.push_str(wrappers);
            }
        }
    };
    by_path(
        &[("pem", PEM_WRAPPERS), ("x509", X509_WRAPPERS)],
        &mut stdlib_wrappers,
    );
    system_wrappers(source, &from_std, &item_imported, &mut stdlib_wrappers);
    http_value_wrappers(source, &mut stdlib_wrappers);
    by_path(
        &[
            ("tar", TAR_WRAPPERS),
            ("zip", ZIP_WRAPPERS),
            ("sql", SQL_WRAPPERS),
        ],
        &mut stdlib_wrappers,
    );
    if HTTP_SECURITY_MARKERS.iter().any(|m| source.contains(m)) {
        stdlib_wrappers.push_str(HTTP_SECURITY_WRAPPERS);
    }
    for (module, items, wrappers) in MODULE_ITEM_WRAPPERS {
        if item_imported(wrappers)
            || (items
                .iter()
                .any(|item| mentions_module_item(source, module, item))
                && from_std(module))
        {
            stdlib_wrappers.push_str(wrappers);
        }
    }
    key_exchange_wrappers(source, &from_std, &item_imported, &mut stdlib_wrappers);
    // The two template modules share the leaf name `template`, so both come in
    // whichever one the program reaches.
    if item_imported(TEMPLATE_WRAPPERS)
        || (["text_template", "html_template"]
            .iter()
            .any(|m| from_std(m))
            && mentions_path(source, "template::"))
        || (mentions_path(source, "text::template::") && from_std("text"))
        || (mentions_path(source, "html::template::") && from_std("html"))
    {
        stdlib_wrappers.push_str(TEMPLATE_WRAPPERS);
    }
    if item_imported(JSON_DUPLICATE_KEYS_WRAPPERS)
        || ((source.contains("DuplicateKeys") || source.contains("duplicate_keys"))
            && (from_std("json") || from_std("yaml")))
    {
        stdlib_wrappers.push_str(JSON_DUPLICATE_KEYS_WRAPPERS);
    }
    let wants_time = item_imported(TIME_TIME_WRAPPERS)
        || ((mentions_path(source, "time::Time") || mentions_module_item(source, "time", "parse"))
            && from_std("time"));
    if wants_time
        || item_imported(TIME_CIVIL_WRAPPERS)
        || (TIME_CIVIL_MARKERS
            .iter()
            .any(|marker| source.contains(marker))
            && from_std("time"))
    {
        stdlib_wrappers.push_str(TIME_CIVIL_WRAPPERS);
        stdlib_wrappers.push_str(&time_zone_data_wrapper(source));
    }
    if wants_time {
        stdlib_wrappers.push_str(TIME_TIME_WRAPPERS);
    }
    // The wrapper sources reach every standard module through its reserved
    // name, which no program, module, or package can declare or import, so no
    // binding of the short name anywhere in the unit can capture them.
    let every: Vec<&str> = WRAPPER_MODULES.iter().map(|(binding, _)| *binding).collect();
    reserve_std_module_heads(&stdlib_wrappers, &every)
}

/// The name the wrapper sources reach the standard module `binding` stands
/// for through, one no program can declare or import.
fn reserved_std_head(binding: &str) -> String {
    format!("{RESERVED_STD_PREFIX}{binding}")
}

/// What a reserved name is the module's usual name prefixed with.
pub(crate) const RESERVED_STD_PREFIX: &str = "__gos_std_";

/// `text` from a wrapper source with each standard module spelled by the
/// name a program writes it with (`errors::Error`), as a reader is shown it.
pub(crate) fn public_std_spelling(text: &str) -> String {
    text.replace(RESERVED_STD_PREFIX, "")
}

/// `text`, a wrapper source, with each standard module in `taken` that it
/// calls through (`path::join`) spelled by its reserved name: the program
/// binds that name to something else (`use wings::urls::path`), which would
/// otherwise capture the call. String text is left as written; an f-string's `{..}`
/// parts are code and are renamed.
fn reserve_std_module_heads(text: &str, taken: &[&str]) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum Ctx {
        Str { interpolates: bool },
        Brace,
    }
    if taken.is_empty() {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    let mut stack: Vec<Ctx> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let in_code = matches!(stack.last(), None | Some(Ctx::Brace));
        if in_code {
            if c == b'"' {
                let interpolates = i > 0
                    && bytes[i - 1] == b'f'
                    && (i < 2 || !(bytes[i - 2].is_ascii_alphanumeric() || bytes[i - 2] == b'_'));
                stack.push(Ctx::Str { interpolates });
                out.push('"');
                i += 1;
                continue;
            }
            if c == b'{' && matches!(stack.last(), Some(Ctx::Brace)) {
                stack.push(Ctx::Brace);
            } else if c == b'}' && matches!(stack.last(), Some(Ctx::Brace)) {
                stack.pop();
                out.push('}');
                i += 1;
                continue;
            }
            let starts_word = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b':');
            if starts_word
                && let Some(binding) = taken.iter().find(|binding| {
                    text[i..].starts_with(*binding) && text[i + binding.len()..].starts_with("::")
                })
            {
                out.push_str(&reserved_std_head(binding));
                i += binding.len();
                continue;
            }
            let ch = text[i..].chars().next().unwrap_or_default();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        // Inside a string.
        let interpolates = matches!(stack.last(), Some(Ctx::Str { interpolates: true }));
        if c == b'\\' && i + 1 < bytes.len() {
            out.push_str(&text[i..i + 2]);
            i += 2;
            continue;
        }
        if c == b'"' {
            stack.pop();
            out.push('"');
            i += 1;
            continue;
        }
        if interpolates && c == b'{' {
            if bytes.get(i + 1) == Some(&b'{') {
                out.push_str("{{");
                i += 2;
                continue;
            }
            stack.push(Ctx::Brace);
            out.push('{');
            i += 1;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or_default();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The standard module each name the wrapper sources call through stands for.
const WRAPPER_MODULES: &[(&str, &str)] = &[
    ("big", "std::math::big"),
    ("collections", "std::collections"),
    ("context", "std::context"),
    ("crypto", "std::crypto"),
    ("errors", "std::errors"),
    ("fd", "std::os::fd"),
    ("ffi", "std::ffi"),
    ("fs", "std::fs"),
    ("hex", "std::encoding::hex"),
    ("http", "std::http"),
    ("json", "std::encoding::json"),
    ("path", "std::path"),
    ("process", "std::process"),
    ("rand", "std::math::rand"),
    ("runtime", "std::runtime"),
    ("signal", "std::os::signal"),
    ("strings", "std::strings"),
    ("sync", "std::sync"),
    ("term", "std::term"),
    ("time", "std::time"),
];

/// The standard modules the injected `generated` source calls through that
/// the program has not bound itself, as `std::` paths. A program reaches a
/// wrapper by an item import alone (`use std::path::Path`), which leaves the
/// module the wrapper's body names out of scope. A name the program binds to
/// anything else, an import or an item of its own, is left to it.
fn wrapper_module_paths(
    generated: &str,
    parsed: &SourceFile,
) -> Vec<(&'static str, Option<String>)> {
    let mut out: Vec<(&'static str, Option<String>)> = WRAPPER_MODULES
        .iter()
        .filter(|(binding, _)| {
            mentions_path(generated, &format!("{binding}::")) && !program_binds(parsed, binding)
        })
        .map(|(_, module)| (*module, None))
        .collect();
    // The wrapper sources reach each module through its reserved name.
    for (binding, module) in WRAPPER_MODULES {
        let reserved = reserved_std_head(binding);
        if generated.contains(&format!("{reserved}::")) {
            out.push((module, Some(reserved)));
        }
    }
    out
}

/// Whether a `use` or a top-level item of `parsed` binds `name` as the head
/// of a path, which is what the generated source spells it as.
fn program_binds(parsed: &SourceFile, name: &str) -> bool {
    use gossamer_ast::{ItemKind, UseTarget};

    // An import inside an inline module binds the name there only, while the
    // generated source sits at the file root.
    let imported = parsed
        .uses
        .iter()
        .filter(|decl| decl.module.is_empty())
        .any(|decl| {
            if let Some(entries) = &decl.list {
                return entries.iter().any(|entry| {
                    entry
                        .alias
                        .as_ref()
                        .map_or(entry.name.name.as_str(), |alias| alias.name.as_str())
                        == name
                });
            }
            let last = match &decl.target {
                UseTarget::Module(path) => path.segments.last().map(|s| s.name.as_str()),
                UseTarget::Project { .. } => None,
            };
            decl.alias
                .as_ref()
                .map(|alias| alias.name.as_str())
                .or(last)
                == Some(name)
        });
    imported
        || parsed.items.iter().any(|item| {
            // A function, constant, or static is a value: `time::sleep` still
            // names the module beside a `fn time`.
            let declared = match &item.kind {
                ItemKind::Struct(decl) => &decl.name,
                ItemKind::Enum(decl) => &decl.name,
                ItemKind::Trait(decl) => &decl.name,
                ItemKind::TypeAlias(decl) => &decl.name,
                ItemKind::Mod(decl) => &decl.name,
                ItemKind::Fn(_)
                | ItemKind::Const(_)
                | ItemKind::Static(_)
                | ItemKind::Impl(_)
                | ItemKind::AttrItem(_) => return false,
            };
            declared.name == name
        })
}

/// The wrapper sets for the host-facing modules `source` reaches: file
/// metadata and directory walks, processes and commands, foreign memory,
/// descriptors and the terminal, signals, and paths.
fn system_wrappers(
    source: &str,
    from_std: &impl Fn(&str) -> bool,
    item_imported: &impl Fn(&str) -> bool,
    out: &mut String,
) {
    if (source.contains("fs::metadata") && from_std("fs")) || item_imported(FS_METADATA_WRAPPERS) {
        out.push_str(FS_METADATA_WRAPPERS);
    }
    // `fs::TempDir` and `fs::TempFile` make theirs through `fs::temp_dir` and
    // `fs::temp_file`.
    if ((source.contains("fs::temp_dir")
        || source.contains("fs::temp_file")
        || source.contains("fs::TempDir")
        || source.contains("fs::TempFile"))
        && from_std("fs"))
        || item_imported(FS_TEMP_DIR_WRAPPERS)
        || item_imported(TEMP_PATH_WRAPPERS)
    {
        out.push_str(FS_TEMP_DIR_WRAPPERS);
    }
    if item_imported(FS_DIR_WRAPPERS)
        || (FS_DIR_MARKERS.iter().any(|m| source.contains(m))
            && (from_std("fs") || from_std("path")))
    {
        out.push_str(FS_DIR_WRAPPERS);
    }
    let wants_command = item_imported(PROCESS_COMMAND_WRAPPERS)
        || (PROCESS_COMMAND_MARKERS.iter().any(|m| source.contains(m)) && from_std("process"));
    if wants_command
        || item_imported(PROCESS_WRAPPERS)
        || (PROCESS_MARKERS.iter().any(|m| source.contains(m)) && from_std("process"))
    {
        out.push_str(PROCESS_WRAPPERS);
    }
    if wants_command {
        out.push_str(PROCESS_COMMAND_WRAPPERS);
    }
    if (mentions_path(source, "ffi::") && from_std("ffi")) || item_imported(FFI_WRAPPERS) {
        out.push_str(FFI_WRAPPERS);
    }
    let wants_term =
        (mentions_path(source, "term::") && from_std("term")) || item_imported(TERM_WRAPPERS);
    if wants_term
        || (mentions_path(source, "fd::") && from_std("fd"))
        || item_imported(FD_WRAPPERS)
        || item_imported(FD_WAIT_WRAPPERS)
    {
        out.push_str(FD_WRAPPERS);
        if mentions_path(source, "fs::") && from_std("fs") {
            out.push_str(FD_FILE_WRAPPERS);
        }
        out.push_str(FD_WAIT_WRAPPERS);
    }
    if wants_term {
        out.push_str(TERM_WRAPPERS);
    }
    if (mentions_path(source, "signal::SIG") && from_std("signal"))
        || item_imported(SIGNAL_WRAPPERS)
    {
        out.push_str(SIGNAL_WRAPPERS);
    }
    value_type_wrappers(source, from_std, item_imported, out);
}

/// The wrapper sets for standard value types and numeric helpers written in
/// Gossamer: mutex guards, paths, the extra collections, buffered I/O,
/// decimals, shell quoting, statistics, random helpers, complex numbers, and
/// self-removing temporary paths.
fn value_type_wrappers(
    source: &str,
    from_std: &impl Fn(&str) -> bool,
    item_imported: &impl Fn(&str) -> bool,
    out: &mut String,
) {
    if source.contains("Mutex") && source.contains("lock") {
        out.push_str(MUTEX_GUARD_WRAPPERS);
    }
    if (source.contains("path::Path") && from_std("path")) || item_imported(PATH_WRAPPERS) {
        out.push_str(PATH_WRAPPERS);
    }
    for (path, module, wrappers) in [
        ("collections::IndexMap", "collections", INDEX_MAP_WRAPPERS),
        ("collections::BitSet", "collections", BIT_SET_WRAPPERS),
        ("bufio::Writer", "bufio", BUFIO_WRITER_WRAPPERS),
        ("bufio::Reader", "bufio", BUFIO_READER_WRAPPERS),
    ] {
        if (mentions_path(source, path) && from_std(module)) || item_imported(wrappers) {
            out.push_str(wrappers);
        }
    }
    let rational = (mentions_path(source, "math::Rational") && from_std("math"))
        || item_imported(RATIONAL_WRAPPERS);
    // `Rational::from_decimal` reads a `Decimal`, so one brings the other.
    if (mentions_path(source, "math::Decimal") && from_std("math"))
        || item_imported(DECIMAL_WRAPPERS)
        || rational
    {
        out.push_str(DECIMAL_WRAPPERS);
    }
    if rational {
        out.push_str(RATIONAL_WRAPPERS);
    }
    let math_calls = |names: &[&str]| {
        from_std("math")
            && names
                .iter()
                .any(|name| mentions_module_item(source, "math", name))
    };
    if (from_std("strings")
        && ["shell_split", "shell_quote", "shell_join"]
            .iter()
            .any(|name| mentions_module_item(source, "strings", name)))
        || item_imported(STRINGS_SHELL_WRAPPERS)
    {
        out.push_str(STRINGS_SHELL_WRAPPERS);
    }
    if math_calls(&[
        "mean",
        "median",
        "variance",
        "stdev",
        "pvariance",
        "pstdev",
        "quantiles",
    ]) || item_imported(MATH_STATS_WRAPPERS)
    {
        out.push_str(MATH_STATS_WRAPPERS);
    }
    if math_calls(&[
        "erf",
        "erfc",
        "gamma",
        "lgamma",
        "factorial",
        "comb",
        "perm",
    ]) || item_imported(MATH_SPECIAL_WRAPPERS)
    {
        out.push_str(MATH_SPECIAL_WRAPPERS);
    }
    let rand_names = [
        "range",
        "range_f64",
        "chance",
        "choose",
        "shuffle",
        "sample",
        "weighted",
        "normal",
        "exponential",
        "from_os",
    ];
    if (from_std("rand")
        && rand_names
            .iter()
            .any(|name| mentions_module_item(source, "rand", name)))
        || item_imported(MATH_RAND_WRAPPERS)
    {
        out.push_str(MATH_RAND_WRAPPERS);
    }
    if math_calls(&["Complex"]) || item_imported(MATH_COMPLEX_WRAPPERS) {
        out.push_str(MATH_COMPLEX_WRAPPERS);
    }
    if ((mentions_path(source, "fs::TempDir") || mentions_path(source, "fs::TempFile"))
        && from_std("fs"))
        || item_imported(TEMP_PATH_WRAPPERS)
    {
        out.push_str(TEMP_PATH_WRAPPERS);
    }
}

/// `fs::TempDir` and `fs::TempFile`: a fresh folder or file that removes
/// itself when the last reference to it goes, as Python's `tempfile` and
/// Rust's `tempfile` crate do. Each is a drop type, so a copy shares the
/// one path, an early `return` or `?` still removes it, and `keep()` leaves
/// it in place and answers its path.
const TEMP_PATH_WRAPPERS: &str = r"
struct __gos_fs_TempDir: Drop {
    path: String
    kept: bool = false

    fn new(prefix: String, parent: Option<String> = None) -> Result<__gos_fs_TempDir, errors::Error> {
        let path = fs::temp_dir(prefix, parent: parent)?
        Ok(__gos_fs_TempDir { path: path })
    }

    fn path(&self) -> String { self.path }

    fn join(&self, name: String) -> String { path::join(self.path, name) }

    fn keep(&mut self) -> String {
        self.kept = true
        self.path
    }

    fn drop(&mut self) {
        if !self.kept { let _ = fs::remove_dir_all(self.path) }
    }
}

struct __gos_fs_TempFile: Drop {
    path: String
    file: fs::File
    kept: bool = false

    fn new(prefix: String, parent: Option<String> = None) -> Result<__gos_fs_TempFile, errors::Error> {
        let file, path = fs::temp_file(prefix, parent: parent)?
        Ok(__gos_fs_TempFile { path: path, file: file })
    }

    fn path(&self) -> String { self.path }

    fn file(&self) -> fs::File { self.file }

    fn keep(&mut self) -> String {
        self.kept = true
        self.path
    }

    fn drop(&mut self) {
        let _ = self.file.close()
        if !self.kept { let _ = fs::remove_file(self.path) }
    }
}
";

/// `math::Decimal`: an exact decimal number, `mantissa / 10^scale`, written
/// in ordinary Gossamer over `math::big::Int` so it behaves the same on every
/// tier. The value is kept canonical (no trailing zero digits after the
/// point, zero at scale 0), so equal numbers are equal structurally. `/`
/// keeps 28 digits after the point, rounding half to even; `div_scaled` and
/// `round` take the digits to keep.
const DECIMAL_WRAPPERS: &str = r#"
struct __gos_math_Decimal {
    mantissa: big::Int
    scale: i64
}

fn __gos_math_decimal_ten_pow(n: i64) -> big::Int { big::int_from_i64(10).pow(n) }

fn __gos_math_decimal_canonical(mantissa: big::Int, scale: i64) -> __gos_math_Decimal {
    let zero = big::int_from_i64(0)
    if mantissa == zero { return __gos_math_Decimal { mantissa: zero, scale: 0 } }
    let ten = big::int_from_i64(10)
    let mut m = mantissa
    let mut s = scale
    while s > 0 && m % ten == zero {
        m = m / ten
        s -= 1
    }
    __gos_math_Decimal { mantissa: m, scale: s }
}

fn __gos_math_decimal_aligned(a: __gos_math_Decimal, b: __gos_math_Decimal) -> (big::Int, big::Int, i64) {
    if a.scale >= b.scale {
        (a.mantissa, b.mantissa * __gos_math_decimal_ten_pow(a.scale - b.scale), a.scale)
    } else {
        (a.mantissa * __gos_math_decimal_ten_pow(b.scale - a.scale), b.mantissa, b.scale)
    }
}

impl __gos_math_Decimal {
    fn parse(text: String) -> Result<__gos_math_Decimal, errors::Error> {
        let trimmed = text.trim()
        let mut digits = ""
        let mut scale = 0
        let mut seen_point = false
        let mut seen_digit = false
        let mut first = true
        for c in trimmed {
            if first && (c == '-' || c == '+') {
                if c == '-' { digits += "-" }
            } else if c == '.' && !seen_point {
                seen_point = true
            } else if c >= '0' && c <= '9' {
                digits += c.to_string()
                seen_digit = true
                if seen_point { scale += 1 }
            } else {
                return Err(errors::new(f"invalid decimal: {text}"))
            }
            first = false
        }
        if !seen_digit { return Err(errors::new(f"invalid decimal: {text}")) }
        let mantissa = big::int_from_str(digits)?
        Ok(__gos_math_decimal_canonical(mantissa, scale))
    }

    fn from_i64(value: i64) -> __gos_math_Decimal {
        __gos_math_Decimal { mantissa: big::int_from_i64(value), scale: 0 }
    }

    fn div_scaled(self, other: __gos_math_Decimal, scale: i64) -> __gos_math_Decimal {
        let shift = scale + other.scale - self.scale
        let mut n = self.mantissa
        let mut d = other.mantissa
        if shift >= 0 { n = n * __gos_math_decimal_ten_pow(shift) } else { d = d * __gos_math_decimal_ten_pow(-shift) }
        let q = n / d
        let r = n % d
        let zero = big::int_from_i64(0)
        let one = big::int_from_i64(1)
        let twice = (r + r).abs()
        let whole = d.abs()
        let negative = (n < zero) != (d < zero)
        let mut rounded = q
        if twice > whole || (twice == whole && q % big::int_from_i64(2) != zero) {
            rounded = if negative { q - one } else { q + one }
        }
        __gos_math_decimal_canonical(rounded, scale)
    }

    fn round(self, scale: i64) -> __gos_math_Decimal {
        if self.scale <= scale { return self }
        self.div_scaled(__gos_math_Decimal::from_i64(1), scale)
    }

    fn abs(self) -> __gos_math_Decimal { __gos_math_Decimal { mantissa: self.mantissa.abs(), scale: self.scale } }

    fn is_zero(self) -> bool { self.mantissa == big::int_from_i64(0) }

    fn to_f64(self) -> f64 { self.to_string().to_f64().unwrap_or(0.0) }
}

impl Add for __gos_math_Decimal {
    fn add(self, o: __gos_math_Decimal) -> __gos_math_Decimal {
        let a, b, s = __gos_math_decimal_aligned(self, o)
        __gos_math_decimal_canonical(a + b, s)
    }
}

impl Sub for __gos_math_Decimal {
    fn sub(self, o: __gos_math_Decimal) -> __gos_math_Decimal {
        let a, b, s = __gos_math_decimal_aligned(self, o)
        __gos_math_decimal_canonical(a - b, s)
    }
}

impl Mul for __gos_math_Decimal {
    fn mul(self, o: __gos_math_Decimal) -> __gos_math_Decimal { __gos_math_decimal_canonical(self.mantissa * o.mantissa, self.scale + o.scale) }
}

impl Div for __gos_math_Decimal {
    fn div(self, o: __gos_math_Decimal) -> __gos_math_Decimal { self.div_scaled(o, 28) }
}

impl Neg for __gos_math_Decimal {
    fn neg(self) -> __gos_math_Decimal { __gos_math_Decimal { mantissa: -self.mantissa, scale: self.scale } }
}

impl Ord for __gos_math_Decimal {
    fn cmp(&self, other: __gos_math_Decimal) -> i64 {
        let a, b, _ = __gos_math_decimal_aligned(*self, other)
        a.cmp(b)
    }
}

impl Display for __gos_math_Decimal {
    fn fmt(&self) -> String {
        let digits = self.mantissa.abs().to_string()
        let negative = self.mantissa < big::int_from_i64(0)
        let sign = if negative { "-" } else { "" }
        if self.scale == 0 { return f"{sign}{digits}" }
        let mut padded = digits
        while padded.len() <= self.scale { padded = "0" + padded }
        let point = padded.len() - self.scale
        f"{sign}{padded.substring(0, point)}.{padded.substring(point, padded.len())}"
    }
}
"#;

/// `math::Rational`: an exact ratio of two `math::big::Int`s, written in
/// ordinary Gossamer like `Decimal`. The value is kept in lowest terms with a
/// positive denominator, so equal numbers are equal structurally; its parts
/// grow without bound under arithmetic. A zero denominator panics as integer
/// division by zero does. The float conversions are runtime leaves: the exact
/// value of an `f64`, and the nearest `f64`, ties to even.
const RATIONAL_WRAPPERS: &str = r#"
struct __gos_math_Rational {
    __num: big::Int
    __den: big::Int
}

fn __gos_math_rational_of(num: big::Int, den: big::Int) -> __gos_math_Rational {
    let zero = big::int_from_i64(0)
    if den == zero { panic("divide by zero") }
    if num == zero { return __gos_math_Rational { __num: zero, __den: big::int_from_i64(1) } }
    let g = num.gcd(den)
    let mut n = num / g
    let mut d = den / g
    if d < zero {
        n = -n
        d = -d
    }
    __gos_math_Rational { __num: n, __den: d }
}

fn __gos_math_rational_digits(text: String) -> bool {
    if text.is_empty() { return false }
    for c in text {
        if c < '0' || c > '9' { return false }
    }
    true
}

impl __gos_math_Rational {
    fn new(numerator: big::Int, denominator: big::Int) -> __gos_math_Rational {
        __gos_math_rational_of(numerator, denominator)
    }

    fn from_i64(value: i64) -> __gos_math_Rational {
        __gos_math_Rational { __num: big::int_from_i64(value), __den: big::int_from_i64(1) }
    }

    fn from_int(value: big::Int) -> __gos_math_Rational {
        __gos_math_Rational { __num: value, __den: big::int_from_i64(1) }
    }

    fn from_decimal(value: __gos_math_Decimal) -> __gos_math_Rational {
        __gos_math_rational_of(value.mantissa, __gos_math_decimal_ten_pow(value.scale))
    }

    fn from_f64(value: f64) -> Result<__gos_math_Rational, errors::Error> {
        let num, den = __gos_rational_from_f64_raw(value)?
        Ok(__gos_math_Rational { __num: big::int_from_str(num)?, __den: big::int_from_str(den)? })
    }

    fn parse(text: String) -> Result<__gos_math_Rational, errors::Error> {
        let trimmed = text.trim()
        let parts = trimmed.split("/")
        if parts.len() == 1 {
            return match __gos_math_Decimal::parse(trimmed) {
                Ok(value) => Ok(__gos_math_Rational::from_decimal(value)),
                Err(_) => Err(errors::new(f"invalid rational: {text}")),
            }
        }
        let head = parts[0]
        let unsigned = if head.starts_with("-") || head.starts_with("+") { head.substring(1, head.byte_len()) } else { head }
        if parts.len() != 2 || !__gos_math_rational_digits(unsigned) || !__gos_math_rational_digits(parts[1]) {
            return Err(errors::new(f"invalid rational: {text}"))
        }
        let den = big::int_from_str(parts[1])?
        if den == big::int_from_i64(0) {
            return Err(errors::new(f"invalid rational: {text} has a zero denominator"))
        }
        Ok(__gos_math_rational_of(big::int_from_str(head)?, den))
    }

    fn numerator(&self) -> big::Int { self.__num }

    fn denominator(&self) -> big::Int { self.__den }

    fn to_f64(&self) -> f64 {
        let text = match __gos_rational_to_f64_raw(self.__num.to_string(), self.__den.to_string()) {
            Ok(text) => text,
            Err(e) => panic(f"rational: a reduced ratio answered {e}"),
        }
        if text == "inf" { return f64::INFINITY }
        if text == "-inf" { return -f64::INFINITY }
        match text.to_f64() {
            Some(value) => value,
            None => panic(f"rational: the runtime answered {text}"),
        }
    }

    fn is_zero(&self) -> bool { self.__num == big::int_from_i64(0) }

    fn is_integer(&self) -> bool { self.__den == big::int_from_i64(1) }

    fn abs(&self) -> __gos_math_Rational { __gos_math_Rational { __num: self.__num.abs(), __den: self.__den } }

    fn recip(&self) -> __gos_math_Rational { __gos_math_rational_of(self.__den, self.__num) }
}

impl Add for __gos_math_Rational {
    fn add(self, o: __gos_math_Rational) -> __gos_math_Rational {
        __gos_math_rational_of(self.__num * o.__den + o.__num * self.__den, self.__den * o.__den)
    }
}

impl Sub for __gos_math_Rational {
    fn sub(self, o: __gos_math_Rational) -> __gos_math_Rational {
        __gos_math_rational_of(self.__num * o.__den - o.__num * self.__den, self.__den * o.__den)
    }
}

impl Mul for __gos_math_Rational {
    fn mul(self, o: __gos_math_Rational) -> __gos_math_Rational {
        __gos_math_rational_of(self.__num * o.__num, self.__den * o.__den)
    }
}

impl Div for __gos_math_Rational {
    fn div(self, o: __gos_math_Rational) -> __gos_math_Rational {
        __gos_math_rational_of(self.__num * o.__den, self.__den * o.__num)
    }
}

impl Neg for __gos_math_Rational {
    fn neg(self) -> __gos_math_Rational { __gos_math_Rational { __num: -self.__num, __den: self.__den } }
}

impl Ord for __gos_math_Rational {
    fn cmp(&self, other: __gos_math_Rational) -> i64 {
        (self.__num * other.__den).cmp(other.__num * self.__den)
    }
}

impl Display for __gos_math_Rational {
    fn fmt(&self) -> String {
        if self.__den == big::int_from_i64(1) { return self.__num.to_string() }
        f"{self.__num}/{self.__den}"
    }
}
"#;

/// `collections::IndexMap`: a map that iterates in insertion order, written in
/// ordinary Gossamer so it behaves the same on every tier. Each key's slot in
/// `order` and `values` is kept in `slots`; replacing a value keeps its slot,
/// and removing a key shifts the later ones down.
const INDEX_MAP_WRAPPERS: &str = r"
struct __gos_collections_IndexMap<K, V> {
    order: Vec<K>
    values: Vec<V>
    slots: Map<K, i64>
}
impl<K, V> __gos_collections_IndexMap<K, V> {
    fn new() -> __gos_collections_IndexMap<K, V> {
        __gos_collections_IndexMap { order: #[], values: #[], slots: Map::new() }
    }
    fn insert(&mut self, key: K, value: V) -> Option<V> {
        match self.slots.get(key) {
            Some(slot) => {
                let previous = self.values[slot]
                self.values[slot] = value
                Some(previous)
            }
            None => {
                self.slots.insert(key, self.order.len())
                self.order.push(key)
                self.values.push(value)
                None
            }
        }
    }
    fn get(&self, key: K) -> Option<V> {
        match self.slots.get(key) {
            Some(slot) => Some(self.values[slot]),
            None => None,
        }
    }
    fn contains_key(&self, key: K) -> bool { self.slots.contains_key(key) }
    fn len(&self) -> i64 { self.order.len() }
    fn is_empty(&self) -> bool { self.order.is_empty() }
    fn remove(&mut self, key: K) -> Option<V> {
        let Some(slot) = self.slots.get(key) else { return None }
        self.slots.remove(key)
        let _ = self.order.remove(slot)
        let value = self.values.remove(slot).unwrap()
        for i in slot..self.order.len() {
            self.slots.insert(self.order[i], i)
        }
        Some(value)
    }
    fn keys(&self) -> Vec<K> { self.order.clone() }
    fn values(&self) -> Vec<V> { self.values.clone() }
    fn entries(&self) -> Vec<(K, V)> {
        let mut out = #[]
        for i in 0..self.order.len() {
            out.push((self.order[i], self.values[i]))
        }
        out
    }
}
";

/// `bufio::Writer`: writes to a file through a buffer of `capacity` bytes
/// (4096 by default). The runtime keeps the buffer with the file, so the
/// bytes reach it before any other call on the file, at `flush`, when the
/// last handle to the file goes, and when the program ends.
const BUFIO_WRITER_WRAPPERS: &str = r"
struct __gos_bufio_Writer { file: fs::File }
impl __gos_bufio_Writer {
    fn new(file: fs::File) -> __gos_bufio_Writer { __gos_bufio_Writer::with_capacity(file, 4096) }
    fn with_capacity(file: fs::File, capacity: i64) -> __gos_bufio_Writer {
        // A closed file refuses the buffer, and every write then reports it.
        let _ = __gos_bufio_buffer_writes_raw(file, capacity)
        __gos_bufio_Writer { file: file }
    }
    fn write(&mut self, text: String) -> Result<i64, errors::Error> { self.file.write(text) }
    fn write_bytes(&mut self, bytes: Vec<u8>) -> Result<i64, errors::Error> { self.file.write_bytes(bytes) }
    fn flush(&mut self) -> Result<(), errors::Error> { self.file.flush() }
}
";

/// `bufio::Reader`: reads a file a chunk at a time, answering it line by
/// line. A line ends at `\n`, which the answer leaves out with a `\r`
/// before it; the last line may end at the end of the file instead.
const BUFIO_READER_WRAPPERS: &str = r"
struct __gos_bufio_Reader { file: fs::File, buf: Vec<u8>, start: i64, at_end: bool }
impl __gos_bufio_Reader {
    fn new(file: fs::File) -> __gos_bufio_Reader { __gos_bufio_Reader { file: file, buf: #[], start: 0, at_end: false } }
    fn fill(&mut self) -> Result<bool, errors::Error> {
        if self.at_end { return Ok(false) }
        let chunk = self.file.read(65536)?
        if chunk.is_empty() {
            self.at_end = true
            return Ok(false)
        }
        if self.start > 0 {
            self.buf = self.buf[self.start..self.buf.len()]
            self.start = 0
        }
        for b in chunk { self.buf.push(b) }
        Ok(true)
    }
    fn take(&mut self, end: i64, next: i64) -> Result<String, errors::Error> {
        let mut stop = end
        if stop > self.start && self.buf[stop - 1] == 13 { stop -= 1 }
        let line = String::from_utf8(self.buf[self.start..stop])?
        self.start = next
        Ok(line)
    }
    fn read_line(&mut self) -> Result<Option<String>, errors::Error> {
        let mut seen = 0
        loop {
            let len = self.buf.len()
            let mut i = self.start + seen
            while i < len {
                if self.buf[i] == 10 { return Ok(Some(self.take(i, i + 1)?)) }
                i += 1
            }
            seen = len - self.start
            if !self.fill()? {
                let len = self.buf.len()
                if self.start >= len { return Ok(None) }
                return Ok(Some(self.take(len, len)?))
            }
        }
    }
    fn lines(&mut self) -> Result<Vec<String>, errors::Error> {
        let mut out = #[]
        while let Some(line) = self.read_line()? { out.push(line) }
        Ok(out)
    }
    fn read_to_string(&mut self) -> Result<String, errors::Error> {
        let mut rest = self.buf[self.start..self.buf.len()]
        self.buf = #[]
        self.start = 0
        while !self.at_end {
            let chunk = self.file.read(65536)?
            if chunk.is_empty() { self.at_end = true }
            for b in chunk { rest.push(b) }
        }
        String::from_utf8(rest)
    }
}
";

/// `collections::BitSet`: a set of non-negative integers kept one bit each in
/// 64-bit words, written in ordinary Gossamer so it behaves the same on every
/// tier.
const BIT_SET_WRAPPERS: &str = r#"
struct __gos_collections_BitSet { words: Vec<u64> }
impl __gos_collections_BitSet {
    fn new() -> __gos_collections_BitSet { __gos_collections_BitSet { words: #[] } }
    fn insert(&mut self, bit: i64) -> bool {
        if bit < 0 { panic(f"BitSet::insert: bit {bit} is negative") }
        let word = bit / 64
        while self.words.len() <= word {
            self.words.push(0)
        }
        let mask = 1u64 << (bit % 64)
        let fresh = self.words[word] & mask == 0
        self.words[word] = self.words[word] | mask
        fresh
    }
    fn contains(&self, bit: i64) -> bool {
        if bit < 0 { return false }
        let word = bit / 64
        word < self.words.len() && self.words[word] & (1u64 << (bit % 64)) != 0
    }
    fn remove(&mut self, bit: i64) -> bool {
        if !self.contains(bit) { return false }
        let word = bit / 64
        self.words[word] = self.words[word] & !(1u64 << (bit % 64))
        true
    }
    fn len(&self) -> i64 {
        let mut count = 0
        for word in self.words {
            let mut rest = word
            while rest != 0 {
                rest = rest & (rest - 1)
                count += 1
            }
        }
        count
    }
    fn is_empty(&self) -> bool { self.len() == 0 }
    fn clear(&mut self) { self.words = #[] }
    fn to_vec(&self) -> Vec<i64> {
        let mut out = #[]
        for w in 0..self.words.len() {
            let word = self.words[w]
            if word == 0 { continue }
            for b in 0..64 {
                if word & (1u64 << b) != 0 { out.push(w * 64 + b) }
            }
        }
        out
    }
}
"#;

/// Real-struct + wrapper source for `std::encoding::pem`. The
/// wrappers fold the leaf intrinsics' tuple/byte returns into real
/// `__gos_pem_Block` structs, which lower natively on every tier.
/// Source substrings that pull in [`HTTP_SECURITY_WRAPPERS`]. Only the
/// request/response-integrated gap surface triggers injection; the bare
/// `csrf::issue_token` / `session::sign` / `cookie::*` primitives are
/// already wired and must not drag the wrappers (and their `use`s) into
/// programs that only touch them.
const HTTP_SECURITY_MARKERS: &[&str] = &[
    "form::Form",
    "form::parse",
    "multipart::parse",
    "multipart::Part",
    "multipart::boundary",
    "form_file",
];

const PEM_WRAPPERS: &str = r"
struct __gos_pem_Block { block_type: String, bytes: Vec<u8> }
fn __gos_pem_decode(s: String) -> Result<__gos_pem_Block, errors::Error> {
    let t, b = __gos_pem_decode_raw(s)?
    Ok(__gos_pem_Block { block_type: t, bytes: b })
}
fn __gos_pem_decode_all(s: String) -> Result<Vec<__gos_pem_Block>, errors::Error> {
    let raws = __gos_pem_decode_all_raw(s)?
    let mut out: Vec<__gos_pem_Block> = Vec::from([])
    for r in raws {
        out.push(__gos_pem_Block { block_type: r.0, bytes: r.1 })
    }
    Ok(out)
}
fn __gos_pem_encode(b: __gos_pem_Block) -> String {
    __gos_pem_encode_raw(b.block_type, b.bytes)
}
";

/// Channel-returning timer wrapper for `std::time`. `time::after(d)` returns a
/// `Receiver` that yields once after `d`, firing on a goroutine that completes,
/// so the result composes with `select` / `while let`.
const TIME_TIMER_WRAPPERS: &str = r"
fn __gos_time_after_fire(tx: Sender<i64>, d: time::Duration) {
    time::sleep(d)
    tx.send(1)
    tx.close()
}
fn __gos_time_after(d: time::Duration) -> Receiver<i64> {
    let tx, rx = channel(1)
    spawn(|| __gos_time_after_fire(tx, d))
    rx
}
";

/// `sync::shield(f)` - runs `f` in a cohort exempt from cancellation, so a
/// cancel landing on an enclosing cohort does not reach the work inside.
/// Written as the `cohort { }` desugar rather than the block so the
/// callable's own value is the wrapper's, which a block expression - whose
/// value is the cohort's outcome - has no room for. `on_error` is `Log`
/// (`1`) for the same reason: `f`'s value is the answer, so a child `f`
/// spawned is named on stderr where it fails rather than silently dropped.
/// `std::tls::ServerConfig`: a live TLS server configuration in the
/// runtime's registry, which `http::serve_tls_config` reads for each
/// connection, so `reload` and `add_sni` reach the next handshake. Its last
/// reference gives the registry entry back; a running server keeps the
/// configuration it holds.
const TLS_SERVER_CONFIG_WRAPPERS: &str = r#"
struct __gos_tls_ServerConfig {
    __id: i64,
}

impl __gos_tls_ServerConfig {
    fn new(cert_pem: String, key_pem: String, client_ca: Option<String> = None, client_auth_optional: bool = false) -> Result<__gos_tls_ServerConfig, errors::Error> {
        let has_ca, ca = match client_ca {
            Some(pem) => (1, pem),
            None => (0, ""),
        }
        let optional = if client_auth_optional { 1 } else { 0 }
        let id = __gos_tls_server_config_new_raw(cert_pem, key_pem, has_ca, ca, optional)?
        Ok(__gos_tls_ServerConfig { __id: id })
    }

    fn add_sni(&self, host: String, cert_pem: String, key_pem: String) -> Result<(), errors::Error> {
        __gos_tls_server_config_add_sni_raw(self.__id, host, cert_pem, key_pem)
    }

    fn reload(&self, cert_pem: String, key_pem: String) -> Result<(), errors::Error> {
        __gos_tls_server_config_reload_raw(self.__id, cert_pem, key_pem)
    }

    fn id(&self) -> i64 {
        self.__id
    }
}

impl Drop for __gos_tls_ServerConfig {
    fn drop(&mut self) {
        let _ = __gos_tls_server_config_release_raw(self.__id)
    }
}
"#;

/// `std::net` DNS record lookups over the runtime's stub resolver, which
/// answers each record's text fields flattened; these fold them into records.
/// `server:` names a nameserver (`host` or `host:port`) in place of the
/// system's.
const NET_DNS_WRAPPERS: &str = r#"
struct __gos_net_Mx {
    host: String,
    preference: i64,
}

struct __gos_net_Srv {
    target: String,
    port: i64,
    priority: i64,
    weight: i64,
}

fn __gos_net_dns_number(field: String) -> Result<i64, errors::Error> {
    match field.to_i64() {
        Some(n) => Ok(n),
        None => Err(errors::new(format("dns: `{}` is not a number", field))),
    }
}

fn __gos_net_lookup_mx(name: String, server: Option<String> = None) -> Result<Vec<__gos_net_Mx>, errors::Error> {
    let fields = __gos_net_dns_raw(name, 15, server.unwrap_or(""))?
    let mut records: Vec<__gos_net_Mx> = Vec::with_capacity(fields.len() / 2)
    let mut at = 0
    while at + 1 < fields.len() {
        records.push(__gos_net_Mx { host: fields[at + 1], preference: __gos_net_dns_number(fields[at])? })
        at += 2
    }
    records.sort_by_key(|r| r.preference)
    Ok(records)
}

fn __gos_net_lookup_srv(name: String, server: Option<String> = None) -> Result<Vec<__gos_net_Srv>, errors::Error> {
    let fields = __gos_net_dns_raw(name, 33, server.unwrap_or(""))?
    let mut records: Vec<__gos_net_Srv> = Vec::with_capacity(fields.len() / 4)
    let mut at = 0
    while at + 3 < fields.len() {
        records.push(__gos_net_Srv {
            target: fields[at + 3],
            port: __gos_net_dns_number(fields[at + 2])?,
            priority: __gos_net_dns_number(fields[at])?,
            weight: __gos_net_dns_number(fields[at + 1])?,
        })
        at += 4
    }
    records.sort_by_key(|r| r.priority)
    Ok(records)
}

fn __gos_net_lookup_txt(name: String, server: Option<String> = None) -> Result<Vec<String>, errors::Error> {
    __gos_net_dns_raw(name, 16, server.unwrap_or(""))
}

fn __gos_net_lookup_cname(name: String, server: Option<String> = None) -> Result<String, errors::Error> {
    let fields = __gos_net_dns_raw(name, 5, server.unwrap_or(""))?
    match fields.first() {
        Some(target) => Ok(target),
        None => Err(errors::new(format("dns: {} has no CNAME record", name))),
    }
}

fn __gos_net_lookup_addr(ip: String, server: Option<String> = None) -> Result<Vec<String>, errors::Error> {
    __gos_net_dns_raw(ip, 12, server.unwrap_or(""))
}
"#;

/// `std::fs::chown` and `std::fs::disk_space`: an owner change whose two ids
/// are each optional, and a filesystem's space as a struct, over the
/// runtime's `gos_rt_fs_chown_raw` / `gos_rt_fs_disk_space_raw` leaves.
const FS_ADMIN_WRAPPERS: &str = r"
struct __gos_fs_DiskSpace {
    total: i64,
    free: i64,
    available: i64,
}

fn __gos_fs_disk_space(path: String) -> Result<__gos_fs_DiskSpace, errors::Error> {
    let total, free, available = __gos_fs_disk_space_raw(path)?
    Ok(__gos_fs_DiskSpace { total: total, free: free, available: available })
}

fn __gos_fs_chown(path: String, uid: Option<i64> = None, gid: Option<i64> = None) -> Result<(), errors::Error> {
    let set_uid, uid_value = match uid {
        Some(id) => (1, id),
        None => (0, 0),
    }
    let set_gid, gid_value = match gid {
        Some(id) => (1, id),
        None => (0, 0),
    }
    __gos_fs_chown_raw(path, set_uid, uid_value, set_gid, gid_value)
}
";

/// `std::encoding::json::DuplicateKeys`: what a key an object (or a YAML
/// mapping) repeats reads as. A call's `duplicate_keys:` argument reaches the
/// runtime as the policy's index, through `__gos_json_duplicate_index`.
const JSON_DUPLICATE_KEYS_WRAPPERS: &str = r"
enum __gos_json_DuplicateKeys {
    Error,
    UseFirst,
    UseLast,
}

fn __gos_json_duplicate_index(keys: __gos_json_DuplicateKeys) -> i64 {
    match keys {
        __gos_json_DuplicateKeys::Error => 0,
        __gos_json_DuplicateKeys::UseFirst => 1,
        __gos_json_DuplicateKeys::UseLast => 2,
    }
}
";

/// `std::net::mail`: an RFC 5322 / MIME message read by the runtime's parser
/// and answered as JSON the typed decode reads into these types, so every
/// tier parses one way.
const MAIL_WRAPPERS: &str = r#"
struct __gos_mail_Address {
    name: String
    email: String
}

impl Display for __gos_mail_Address {
    fn fmt(&self) -> String {
        let email = __gos_mail_addr_spec(self.email)
        if self.name.is_empty() { email } else { f"{__gos_mail_display_name(self.name)} <{email}>" }
    }
}

fn __gos_mail_is_alnum(c: char) -> bool {
    (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')
}

fn __gos_mail_is_atext(c: char) -> bool {
    __gos_mail_is_alnum(c) || "!#$%&'*+-/=?^_`{|}~".contains(c.to_string())
}

fn __gos_mail_quote(text: String) -> String {
    let mut quoted = "\""
    for c in text {
        if c == '"' || c == '\\' { quoted += "\\" }
        quoted += c.to_string()
    }
    quoted + "\""
}

fn __gos_mail_display_name(name: String) -> String {
    let mut printable = true
    let mut plain = true
    for c in name {
        let code = c as u32
        if code < 32 || code > 126 {
            printable = false
        } else if !(c == ' ' || __gos_mail_is_atext(c)) {
            plain = false
        }
    }
    if !printable { return __gos_mail_encoded_words(name) }
    if plain && !name.starts_with(" ") && !name.ends_with(" ") && !name.contains("  ") { return name }
    __gos_mail_quote(name)
}

fn __gos_mail_encoded_words(text: String) -> String {
    let mut words: Vec<String> = #[]
    let mut payload = ""
    for c in text {
        let piece = if __gos_mail_is_alnum(c) || c == '!' || c == '*' || c == '+' || c == '-' || c == '/' {
            c.to_string()
        } else if c == ' ' {
            "_"
        } else {
            let mut hex = ""
            for b in c.to_string().bytes() { hex += f"={b:02x}".to_uppercase() }
            hex
        }
        if payload.byte_len() + piece.byte_len() > 63 {
            words.push(f"=?utf-8?q?{payload}?=")
            payload = ""
        }
        payload += piece
    }
    words.push(f"=?utf-8?q?{payload}?=")
    words.join(" ")
}

fn __gos_mail_is_dot_atom(text: String) -> bool {
    if text.is_empty() || text.starts_with(".") || text.ends_with(".") || text.contains("..") { return false }
    for c in text {
        if !(c == '.' || __gos_mail_is_atext(c) || c as u32 > 127) { return false }
    }
    true
}

fn __gos_mail_addr_spec(email: String) -> String {
    let Some((local, domain)) = email.rsplit_once("@") else { return email }
    if __gos_mail_is_dot_atom(local) { email } else { f"{__gos_mail_quote(local)}@{domain}" }
}

fn __gos_mail_parse_address(text: String) -> Result<__gos_mail_Address, errors::Error> {
    json::decode::<__gos_mail_Address>(__gos_mail_address_raw(text)?)
}

fn __gos_mail_parse_address_list(text: String) -> Result<Vec<__gos_mail_Address>, errors::Error> {
    json::decode::<Vec<__gos_mail_Address>>(__gos_mail_address_list_raw(text)?)
}
"#;

/// `std::net::netip::Prefix`, after Go's `netip.Prefix`: an address kept as
/// written and a length, over the runtime's address arithmetic. Addresses go
/// out lazily, so even an IPv6 /64 iterates.
const NETIP_PREFIX_WRAPPERS: &str = r#"
struct __gos_netip_Prefix {
    __addr: String,
    __bits: i64,
}

impl __gos_netip_Prefix {
    fn parse(text: String) -> Result<__gos_netip_Prefix, errors::Error> {
        let addr, bits = __gos_netip_prefix_raw(text)?
        Ok(__gos_netip_Prefix { __addr: addr, __bits: bits })
    }
    fn addr(&self) -> String {
        self.__addr
    }
    fn bits(&self) -> i64 {
        self.__bits
    }
    fn is_v4(&self) -> bool {
        !self.__addr.contains(":")
    }
    fn masked(&self) -> __gos_netip_Prefix {
        __gos_netip_Prefix { __addr: __gos_netip_prefix_at(0, self.__addr, self.__bits), __bits: self.__bits }
    }
    fn first(&self) -> String {
        __gos_netip_prefix_at(1, self.__addr, self.__bits)
    }
    fn last(&self) -> String {
        __gos_netip_prefix_at(2, self.__addr, self.__bits)
    }
    fn contains(&self, addr: String) -> bool {
        match __gos_netip_prefix_contains_raw(self.__addr, self.__bits, addr) {
            Ok(inside) => inside,
            Err(_) => false,
        }
    }
    fn overlaps(&self, other: __gos_netip_Prefix) -> bool {
        match __gos_netip_prefix_overlaps_raw(self.__addr, self.__bits, other.__addr, other.__bits) {
            Ok(shared) => shared,
            Err(_) => false,
        }
    }
    fn addresses(&self) -> __gos_netip_PrefixAddresses {
        __gos_netip_PrefixAddresses { __next: self.first(), __last: self.last(), __done: false }
    }
}

impl Display for __gos_netip_Prefix {
    fn fmt(&self) -> String {
        f"{self.__addr}/{self.__bits}"
    }
}

fn __gos_netip_prefix_at(op: i64, addr: String, bits: i64) -> String {
    match __gos_netip_prefix_op_raw(op, addr, bits) {
        Ok(text) => text,
        Err(e) => panic(f"netip: a parsed prefix answered {e}"),
    }
}

struct __gos_netip_PrefixAddresses {
    __next: String,
    __last: String,
    __done: bool,
}

impl Iterator for __gos_netip_PrefixAddresses {
    type Item = String
    fn next(&mut self) -> Option<String> {
        if self.__done {
            return None
        }
        let current = self.__next
        if current == self.__last {
            self.__done = true
        } else {
            self.__next = __gos_netip_prefix_at(3, current, 0)
        }
        Some(current)
    }
}
"#;

/// `crypto::ecdh::SharedSecret` / `crypto::mlkem::SharedSecret` /
/// `crypto::xwing::SharedSecret`: the secret a
/// key agreement or an encapsulation produces. Its main path is a key derived
/// through HKDF; the bytes themselves come only through `raw_bytes()`, and
/// printing one shows no bytes.
const SHARED_SECRET_WRAPPERS: &str = r#"
struct __gos_crypto_SharedSecret {
    __bytes: Vec<u8>,
}

impl __gos_crypto_SharedSecret {
    fn hkdf_sha256(&self, salt: Vec<u8>, info: Vec<u8>, length: i64) -> Result<Vec<u8>, errors::Error> {
        crypto::kdf::hkdf_sha256(self.__bytes, salt, info, length)
    }
    fn hkdf_sha384(&self, salt: Vec<u8>, info: Vec<u8>, length: i64) -> Result<Vec<u8>, errors::Error> {
        crypto::kdf::hkdf_sha384(self.__bytes, salt, info, length)
    }
    fn raw_bytes(&self) -> Vec<u8> {
        self.__bytes
    }
}

impl Display for __gos_crypto_SharedSecret {
    fn fmt(&self) -> String {
        "SharedSecret(..)"
    }
}

impl Debug for __gos_crypto_SharedSecret {
    fn fmt(&self) -> String {
        "SharedSecret(..)"
    }
}
"#;

/// `crypto::ecdh`: X25519, P-256, and P-384 key agreement over the runtime's
/// leaves, which refuse a peer key off the curve and an all-zero X25519 result.
const ECDH_WRAPPERS: &str = r"
fn __gos_ecdh_x25519_keypair() -> Result<(Vec<u8>, Vec<u8>), errors::Error> {
    let secret, public = __gos_ecdh_keypair_raw(0)?
    Ok((secret, public))
}

fn __gos_ecdh_x25519(secret: Vec<u8>, peer_public: Vec<u8>) -> Result<__gos_crypto_SharedSecret, errors::Error> {
    Ok(__gos_crypto_SharedSecret { __bytes: __gos_ecdh_agree_raw(0, secret, peer_public)? })
}

fn __gos_ecdh_p256_keypair() -> Result<(Vec<u8>, Vec<u8>), errors::Error> {
    let secret, public = __gos_ecdh_keypair_raw(1)?
    Ok((secret, public))
}

fn __gos_ecdh_p256(secret: Vec<u8>, peer_public: Vec<u8>) -> Result<__gos_crypto_SharedSecret, errors::Error> {
    Ok(__gos_crypto_SharedSecret { __bytes: __gos_ecdh_agree_raw(1, secret, peer_public)? })
}

fn __gos_ecdh_p384_keypair() -> Result<(Vec<u8>, Vec<u8>), errors::Error> {
    let secret, public = __gos_ecdh_keypair_raw(2)?
    Ok((secret, public))
}

fn __gos_ecdh_p384(secret: Vec<u8>, peer_public: Vec<u8>) -> Result<__gos_crypto_SharedSecret, errors::Error> {
    Ok(__gos_crypto_SharedSecret { __bytes: __gos_ecdh_agree_raw(2, secret, peer_public)? })
}
";

/// `crypto::mlkem`: ML-KEM-768 and ML-KEM-1024 (FIPS 203) over the runtime's
/// leaves. A decapsulation key is its 64-byte seed.
const MLKEM_WRAPPERS: &str = r"
fn __gos_mlkem_keypair_768() -> Result<(Vec<u8>, Vec<u8>), errors::Error> {
    let decapsulation_key, encapsulation_key = __gos_mlkem_keypair_raw(768)?
    Ok((decapsulation_key, encapsulation_key))
}

fn __gos_mlkem_encapsulate_768(encapsulation_key: Vec<u8>) -> Result<(Vec<u8>, __gos_crypto_SharedSecret), errors::Error> {
    let ciphertext, secret = __gos_mlkem_encapsulate_raw(768, encapsulation_key)?
    Ok((ciphertext, __gos_crypto_SharedSecret { __bytes: secret }))
}

fn __gos_mlkem_decapsulate_768(decapsulation_key: Vec<u8>, ciphertext: Vec<u8>) -> Result<__gos_crypto_SharedSecret, errors::Error> {
    Ok(__gos_crypto_SharedSecret { __bytes: __gos_mlkem_decapsulate_raw(768, decapsulation_key, ciphertext)? })
}

fn __gos_mlkem_keypair_1024() -> Result<(Vec<u8>, Vec<u8>), errors::Error> {
    let decapsulation_key, encapsulation_key = __gos_mlkem_keypair_raw(1024)?
    Ok((decapsulation_key, encapsulation_key))
}

fn __gos_mlkem_encapsulate_1024(encapsulation_key: Vec<u8>) -> Result<(Vec<u8>, __gos_crypto_SharedSecret), errors::Error> {
    let ciphertext, secret = __gos_mlkem_encapsulate_raw(1024, encapsulation_key)?
    Ok((ciphertext, __gos_crypto_SharedSecret { __bytes: secret }))
}

fn __gos_mlkem_decapsulate_1024(decapsulation_key: Vec<u8>, ciphertext: Vec<u8>) -> Result<__gos_crypto_SharedSecret, errors::Error> {
    Ok(__gos_crypto_SharedSecret { __bytes: __gos_mlkem_decapsulate_raw(1024, decapsulation_key, ciphertext)? })
}
";

/// `crypto::xwing`: X-Wing (ML-KEM-768 with X25519) over the ML-KEM leaves,
/// whose selector `0x647a` names it. A decapsulation key is its 32-byte seed.
const XWING_WRAPPERS: &str = r"
fn __gos_xwing_keypair() -> Result<(Vec<u8>, Vec<u8>), errors::Error> {
    let decapsulation_key, encapsulation_key = __gos_mlkem_keypair_raw(0x647a)?
    Ok((decapsulation_key, encapsulation_key))
}

fn __gos_xwing_encapsulate(encapsulation_key: Vec<u8>) -> Result<(Vec<u8>, __gos_crypto_SharedSecret), errors::Error> {
    let ciphertext, secret = __gos_mlkem_encapsulate_raw(0x647a, encapsulation_key)?
    Ok((ciphertext, __gos_crypto_SharedSecret { __bytes: secret }))
}

fn __gos_xwing_decapsulate(decapsulation_key: Vec<u8>, ciphertext: Vec<u8>) -> Result<__gos_crypto_SharedSecret, errors::Error> {
    Ok(__gos_crypto_SharedSecret { __bytes: __gos_mlkem_decapsulate_raw(0x647a, decapsulation_key, ciphertext)? })
}
";

/// `std::text::template` and `std::html::template`: a `Template` holds an id
/// into the runtime's registry of parsed templates, so it parses once and
/// renders any number of times; its last reference gives the entry back.
/// `t.render(data)` and `template::render(source, data)` encode `data` where
/// the call is written (HIR `template_render`), reaching the `_parsed` and
/// `_encoded` functions here with its JSON text.
const TEMPLATE_WRAPPERS: &str = r"
enum __gos_template_MissingKey {
    Error,
    Empty,
}

fn __gos_template_strict(missing_key: __gos_template_MissingKey) -> i64 {
    match missing_key {
        __gos_template_MissingKey::Error => 1,
        __gos_template_MissingKey::Empty => 0,
    }
}

struct __gos_text_template_Template {
    __id: i64,
}

impl __gos_text_template_Template {
    fn parse(source: String, missing_key: __gos_template_MissingKey = __gos_template_MissingKey::Error) -> Result<__gos_text_template_Template, errors::Error> {
        let id = __gos_template_new_raw(source, 0, __gos_template_strict(missing_key))?
        Ok(__gos_text_template_Template { __id: id })
    }
}

impl Drop for __gos_text_template_Template {
    fn drop(&mut self) {
        let _ = __gos_template_release_raw(self.__id)
    }
}

fn __gos_text_template_render_parsed(template: __gos_text_template_Template, data: Result<String, errors::Error>) -> Result<String, errors::Error> {
    __gos_template_render_raw(template.__id, data?)
}

fn __gos_text_template_render_encoded(source: String, data: Result<String, errors::Error>) -> Result<String, errors::Error> {
    __gos_template_render_source_raw(source, 0, data?)
}

struct __gos_html_template_Template {
    __id: i64,
}

impl __gos_html_template_Template {
    fn parse(source: String, missing_key: __gos_template_MissingKey = __gos_template_MissingKey::Error) -> Result<__gos_html_template_Template, errors::Error> {
        let id = __gos_template_new_raw(source, 1, __gos_template_strict(missing_key))?
        Ok(__gos_html_template_Template { __id: id })
    }
}

impl Drop for __gos_html_template_Template {
    fn drop(&mut self) {
        let _ = __gos_template_release_raw(self.__id)
    }
}

fn __gos_html_template_render_parsed(template: __gos_html_template_Template, data: Result<String, errors::Error>) -> Result<String, errors::Error> {
    __gos_template_render_raw(template.__id, data?)
}

fn __gos_html_template_render_encoded(source: String, data: Result<String, errors::Error>) -> Result<String, errors::Error> {
    __gos_template_render_source_raw(source, 1, data?)
}
";

/// `std::image`: an `Image` is a value holding its size and RGBA8 bytes, row
/// by row, so it copies and shares like any struct. The runtime leaves decode,
/// encode, fill, and resample those bytes, each checking the pixel limit
/// before it allocates.
const IMAGE_WRAPPERS: &str = r#"
struct __gos_image_Rgba {
    r: u8
    g: u8
    b: u8
    a: u8
}

struct __gos_image_Image {
    cols: i64
    rows: i64
    rgba: Vec<u8>
}

impl __gos_image_Image {
    fn new(width: i64, height: i64) -> Result<__gos_image_Image, errors::Error> {
        __gos_image_Image::filled(width, height, __gos_image_Rgba { r: 0, g: 0, b: 0, a: 0 })
    }
    fn filled(width: i64, height: i64, color: __gos_image_Rgba) -> Result<__gos_image_Image, errors::Error> {
        let rgba = __gos_image_filled_raw(width, height, color.r as i64, color.g as i64, color.b as i64, color.a as i64)?
        Ok(__gos_image_Image { cols: width, rows: height, rgba: rgba })
    }
    fn from_rgba(width: i64, height: i64, pixels: Vec<u8>) -> Result<__gos_image_Image, errors::Error> {
        __gos_image_check_raw(width, height, pixels.len())?
        Ok(__gos_image_Image { cols: width, rows: height, rgba: pixels })
    }
    fn width(&self) -> i64 { self.cols }
    fn height(&self) -> i64 { self.rows }
    fn pixels(&self) -> Vec<u8> { self.rgba }
    fn pixel(&self, x: i64, y: i64) -> Option<__gos_image_Rgba> {
        if x < 0 || y < 0 || x >= self.cols || y >= self.rows { return None }
        let at = (y * self.cols + x) * 4
        Some(__gos_image_Rgba { r: self.rgba[at], g: self.rgba[at + 1], b: self.rgba[at + 2], a: self.rgba[at + 3] })
    }
    fn set_pixel(&mut self, x: i64, y: i64, color: __gos_image_Rgba) {
        if x < 0 || y < 0 || x >= self.cols || y >= self.rows {
            panic(f"Image::set_pixel: ({x}, {y}) is outside a {self.cols}x{self.rows} image")
        }
        let at = (y * self.cols + x) * 4
        self.rgba[at] = color.r
        self.rgba[at + 1] = color.g
        self.rgba[at + 2] = color.b
        self.rgba[at + 3] = color.a
    }
    fn resize(&self, width: i64, height: i64) -> Result<__gos_image_Image, errors::Error> {
        let rgba = __gos_image_resize_raw(self.rgba, self.cols, self.rows, width, height)?
        Ok(__gos_image_Image { cols: width, rows: height, rgba: rgba })
    }
    fn encode_png(&self) -> Result<Vec<u8>, errors::Error> {
        __gos_image_encode_png_raw(self.rgba, self.cols, self.rows)
    }
    fn encode_jpeg(&self, quality: i64 = 90) -> Result<Vec<u8>, errors::Error> {
        __gos_image_encode_jpeg_raw(self.rgba, self.cols, self.rows, quality)
    }
}

fn __gos_image_decode(bytes: Vec<u8>) -> Result<__gos_image_Image, errors::Error> {
    let width, height, rgba = __gos_image_decode_raw(bytes)?
    Ok(__gos_image_Image { cols: width, rows: height, rgba: rgba })
}

fn __gos_image_set_max_pixels(limit: i64) -> Result<(), errors::Error> {
    __gos_image_set_max_pixels_raw(limit)
}
"#;

/// `std::encoding::json::Decoder`: the JSON values of a file one at a time,
/// separated by whitespace (NDJSON among them), read a chunk at a time so a
/// stream larger than memory decodes in the space of its largest value. The
/// scan resumes where the last chunk ended, so a value spanning many chunks is
/// read once.
const JSON_DECODER_WRAPPERS: &str = r#"
struct __gos_json_Decoder {
    file: fs::File,
    buf: Vec<u8>,
    start: i64,
    pos: i64,
    kind: i64,
    depth: i64,
    in_text: bool,
    escaped: bool,
    at_end: bool,
    dropped: i64,
    value_at: i64,
}
impl __gos_json_Decoder {
    fn new(file: fs::File) -> __gos_json_Decoder {
        __gos_json_Decoder {
            file: file,
            buf: #[],
            start: 0,
            pos: 0,
            kind: 0,
            depth: 0,
            in_text: false,
            escaped: false,
            at_end: false,
            dropped: 0,
            value_at: 0,
        }
    }
    fn offset(&self) -> i64 { self.value_at }
    fn fill(&mut self) -> Result<bool, errors::Error> {
        if self.at_end { return Ok(false) }
        let chunk = self.file.read(65536)?
        if chunk.is_empty() {
            self.at_end = true
            return Ok(false)
        }
        if self.start > 0 {
            self.buf = self.buf[self.start..self.buf.len()]
            self.dropped += self.start
            self.pos -= self.start
            self.start = 0
        }
        for b in chunk { self.buf.push(b) }
        Ok(true)
    }
    fn delimits(b: u8) -> bool {
        b == 32 || b == 9 || b == 10 || b == 13 || b == 34 || b == 44 || b == 58 ||
            b == 91 || b == 93 || b == 123 || b == 125
    }
    fn scan(&mut self) -> i64 {
        let len = self.buf.len()
        while self.pos < len {
            let b = self.buf[self.pos]
            self.pos += 1
            if self.kind == 0 {
                if b == 32 || b == 9 || b == 10 || b == 13 {
                    self.start = self.pos
                } else if b == 34 {
                    self.kind = 1
                    self.in_text = true
                } else if b == 91 || b == 123 {
                    self.kind = 2
                    self.depth = 1
                } else if b == 44 || b == 58 || b == 93 || b == 125 {
                    return self.pos
                } else {
                    self.kind = 3
                }
            } else if self.in_text {
                if self.escaped {
                    self.escaped = false
                } else if b == 92 {
                    self.escaped = true
                } else if b == 34 {
                    self.in_text = false
                    if self.kind == 1 { return self.pos }
                }
            } else if self.kind == 3 {
                if __gos_json_Decoder::delimits(b) {
                    self.pos -= 1
                    return self.pos
                }
            } else if b == 34 {
                self.in_text = true
            } else if b == 91 || b == 123 {
                self.depth += 1
            } else if b == 93 || b == 125 {
                self.depth -= 1
                if self.depth == 0 { return self.pos }
            }
        }
        if self.kind == 3 && self.at_end { return len }
        -1
    }
    fn next_text(&mut self) -> Result<Option<String>, errors::Error> {
        loop {
            let end = self.scan()
            if end >= 0 {
                self.value_at = self.dropped + self.start
                let text = String::from_utf8(self.buf[self.start..end])?
                self.start = end
                self.pos = end
                self.kind = 0
                return Ok(Some(text))
            }
            if !self.fill()? {
                if self.kind == 0 { return Ok(None) }
                if self.kind != 3 {
                    let at = self.dropped + self.start
                    return Err(errors::new(f"json::Decoder: the input ends inside the value at byte {at}"))
                }
            }
        }
    }
    fn next(&mut self) -> Result<Option<json::Value>, errors::Error> {
        let Some(text) = self.next_text()? else { return Ok(None) }
        match json::parse(text) {
            Ok(value) => Ok(Some(value)),
            Err(e) => Err(errors::wrap(e, f"json::Decoder: the value at byte {self.value_at}")),
        }
    }
}
"#;

/// `std::encoding::json::entries`: an object's members as `(key, value)`
/// pairs in key order. Compiled code fills the list in one pass over the
/// object; where that does not apply the list is made with `keys` and `get`.
const JSON_ENTRIES_WRAPPERS: &str = r"
fn __gos_json_entries(value: json::Value) -> Option<Vec<(String, json::Value)>> {
    let count: i64 = __gos_json_member_count_raw(value)
    if count >= 0 {
        let mut listed: Vec<(String, json::Value)> = Vec::with_capacity(count)
        let filled: i64 = __gos_json_entries_into_raw(value, listed)
        if filled == count { return Some(listed) }
    }
    let keys = json::keys(value)?
    let mut members: Vec<(String, json::Value)> = Vec::with_capacity(keys.len())
    for key in keys {
        if let Some(member) = json::get(value, key) {
            members.push((key, member))
        }
    }
    Some(members)
}
";

const SYNC_SHIELD_WRAPPERS: &str = r"
fn __gos_sync_shield<T>(f: Fn() -> T) -> T {
    runtime::cohort_push(0, 0, 0, 1, 1, 0)
    defer runtime::cohort_pop()
    let value = f()
    let _ = runtime::cohort_join()
    value
}
";

/// `sync::with_timeout(f, ms)` - runs `f` on a child of a cohort bounded by
/// `ms`. The bound is a runtime value, which a `cohort(timeout: ..)` header
/// cannot take, so this is written as the desugar the header compiles to.
/// The child's value comes back through its join handle once the cohort has
/// joined it.
const SYNC_TIMEOUT_WRAPPERS: &str = r#"
fn __gos_sync_with_timeout<T>(f: Fn() -> T, ms: i64) -> Result<T, errors::Error> {
    runtime::cohort_push(0, ms, 0, 0, 0, 0)
    defer runtime::cohort_pop()
    let child = spawn(|| f(), reason: "sync::with_timeout")
    runtime::cohort_join().map_err(|e| errors::wrap(e, format("sync::with_timeout: bound of {} ms", ms)))?
    child.join().map_err(|e| errors::new(format("sync::with_timeout: {}", e)))
}
"#;

/// `time::Ticker`: the tick count every `interval`, counted from when the
/// ticker was made, so the ticks do not drift with the time a receiver takes.
/// A receiver that falls behind gets the count of the latest tick at once, as
/// Go's ticker drops the ticks no one waited for. `recv` waits for the next
/// tick itself; `channel` starts the one goroutine that sends the ticks, for
/// `select`, after which `recv` reads that channel too. The ticker stops when
/// its last reference goes or at `stop()`, and a waiting receiver, or the
/// goroutine, wakes at once to end.
const TIME_TICKER_WRAPPERS: &str = r#"
/// Milliseconds from `waited` until the tick due `due` nanoseconds after the
/// ticker's start, rounded up so a wait never ends before its tick.
fn __gos_time_ticker_ms_until(due: i64, waited: i64) -> i64 {
    (due - waited + 999999) / 1000000
}

fn __gos_time_ticker_run(ticks: Sender<i64>, live: context::Context, start: i64, every_ns: i64) {
    let mut count = 0
    loop {
        let next = (count + 1) * every_ns
        let waited = time::monotonic_nanos() - start
        if next > waited {
            if !time::sleep_ctx(live, __gos_time_ticker_ms_until(next, waited)) { break }
        }
        if live.is_cancelled() { break }
        count = (time::monotonic_nanos() - start) / every_ns
        let _ = ticks.try_send(count)
    }
    ticks.close()
}

fn __gos_time_ticker_feed(ticks: Sender<i64>, live: context::Context, start: i64, every_ns: i64) {
    spawn(|| __gos_time_ticker_run(ticks, live, start, every_ns))
}

struct __gos_time_Ticker: Drop {
    start: i64
    every_ns: i64
    live: context::Context
    /// The count `recv` answered last.
    delivered: sync::AtomicI64
    /// 1 once `channel` has started the goroutine that sends the ticks.
    feeding: sync::AtomicI64
    ticks: Receiver<i64>
    sender: Sender<i64>

    fn new(interval: time::Duration) -> __gos_time_Ticker {
        let every_ns = interval.as_nanos()
        if every_ns <= 0 { panic(f"time::Ticker::new: the interval is {every_ns} ns; a ticker needs a positive one") }
        let tx, rx = channel(1)
        __gos_time_Ticker {
            start: time::monotonic_nanos(),
            every_ns: every_ns,
            live: context::Context::with_cancel(context::Context::background()),
            delivered: sync::AtomicI64::new(0),
            feeding: sync::AtomicI64::new(0),
            ticks: rx,
            sender: tx,
        }
    }

    fn recv(&self) -> Option<i64> {
        if self.feeding.load() != 0 { return self.ticks.recv() }
        if self.live.is_cancelled() { return None }
        let due = (self.delivered.load() + 1) * self.every_ns
        let waited = time::monotonic_nanos() - self.start
        if due > waited {
            if !time::sleep_ctx(self.live, __gos_time_ticker_ms_until(due, waited)) { return None }
        }
        if self.live.is_cancelled() { return None }
        let count = (time::monotonic_nanos() - self.start) / self.every_ns
        self.delivered.store(count)
        Some(count)
    }

    fn channel(&self) -> Receiver<i64> {
        if self.feeding.compare_exchange(0, 1) {
            __gos_time_ticker_feed(self.sender, self.live, self.start, self.every_ns)
        }
        self.ticks
    }

    fn stop(&self) {
        self.live.cancel()
        if self.feeding.compare_exchange(0, 1) { self.sender.close() }
    }

    fn drop(&mut self) { self.stop() }
}
"#;

/// `sync::Semaphore`: a weighted counting semaphore. Its permits are tokens
/// in a channel the semaphore fills when it is made, and `acquire(n)` answers
/// a `Permit` that puts its tokens back when its last reference goes.
///
/// A weight-1 acquire takes one token straight from the channel. An acquire
/// of more takes the semaphore's turn first, so two of them cannot each end
/// up holding part of what they need. While one waits, weight-1 acquires
/// queue for the turn too, so they cannot keep it waiting forever. A wait a
/// cancelled cohort ends answers a permit for the tokens it took.
const SYNC_SEMAPHORE_WRAPPERS: &str = r#"
struct __gos_sync_Permit: Drop {
    tokens: Sender<i64>
    weight: i64

    fn weight(&self) -> i64 { self.weight }

    fn drop(&mut self) {
        let mut given = 0
        while given < self.weight {
            self.tokens.send(1)
            given += 1
        }
    }
}

struct __gos_sync_Semaphore {
    tokens: Sender<i64>
    pool: Receiver<i64>
    turn: Sender<i64>
    waiting: Receiver<i64>
    /// How many acquires of more than one token are waiting for the turn or
    /// holding it.
    weighted: sync::AtomicI64
    size: i64

    fn new(permits: i64) -> __gos_sync_Semaphore {
        if permits < 1 { panic(f"sync::Semaphore::new: {permits} permits; a semaphore holds at least one") }
        let tokens, pool = channel(permits)
        let mut filled = 0
        while filled < permits {
            tokens.send(1)
            filled += 1
        }
        let turn, waiting = channel(1)
        turn.send(1)
        __gos_sync_Semaphore {
            tokens: tokens,
            pool: pool,
            turn: turn,
            waiting: waiting,
            weighted: sync::AtomicI64::new(0),
            size: permits,
        }
    }

    fn size(&self) -> i64 { self.size }

    fn acquire(&self, weight: i64 = 1) -> __gos_sync_Permit {
        if weight < 0 || weight > self.size {
            panic(f"sync::Semaphore::acquire: weight {weight} is outside 0..={self.size}")
        }
        if weight == 1 && self.weighted.load() == 0 {
            let taken = match self.pool.recv() {
                Some(_) => 1,
                None => 0,
            }
            return __gos_sync_Permit { tokens: self.tokens, weight: taken }
        }
        if weight > 1 { let _ = self.weighted.fetch_add(1) }
        let _ = self.waiting.recv()
        let mut taken = 0
        while taken < weight {
            match self.pool.recv() {
                Some(_) => taken += 1,
                None => break,
            }
        }
        self.turn.send(1)
        if weight > 1 { let _ = self.weighted.fetch_sub(1) }
        __gos_sync_Permit { tokens: self.tokens, weight: taken }
    }

    fn try_acquire(&self, weight: i64 = 1) -> Option<__gos_sync_Permit> {
        if weight < 0 || weight > self.size { return None }
        if weight == 1 && self.weighted.load() == 0 {
            return match self.pool.try_recv() {
                Some(_) => Some(__gos_sync_Permit { tokens: self.tokens, weight: 1 }),
                None => None,
            }
        }
        // Another acquire holding the turn may be waiting for tokens, so a
        // try that finds the turn taken answers at once instead of waiting.
        if self.waiting.try_recv().is_none() { return None }
        let mut taken = 0
        while taken < weight {
            match self.pool.try_recv() {
                Some(_) => taken += 1,
                None => break,
            }
        }
        self.turn.send(1)
        let permit = __gos_sync_Permit { tokens: self.tokens, weight: taken }
        if taken < weight { return None }
        Some(permit)
    }
}
"#;

/// `sync::Map<K, V>`: a map many goroutines share. The map is kept in an
/// `RwLock`, so reads run at the same time and each write runs alone; a write
/// that panics leaves the map as it was. Written in Gossamer so it behaves the
/// same on every tier. `sync::Map` with no type arguments maps `String` to
/// `String`. The built-in map is named `collections::Map`, since a program
/// that imports `std::sync::Map` binds the bare `Map` to this type.
const SYNC_MAP_WRAPPERS: &str = r"
struct __gos_sync_Map<K = String, V = String> {
    lock: sync::RwLock<collections::Map<K, V>>
}

impl<K, V> __gos_sync_Map<K, V> {
    fn new() -> __gos_sync_Map<K, V> {
        __gos_sync_Map { lock: sync::RwLock::new(collections::Map::new()) }
    }

    fn insert(&self, key: K, value: V) -> Option<V> {
        let mut previous = None
        let _ = self.lock.with_write(|mut entries| {
            previous = entries.insert(key, value)
            entries
        })
        previous
    }

    fn set(&self, key: K, value: V) -> Option<V> {
        self.insert(key, value)
    }

    fn get(&self, key: K) -> Option<V> {
        self.lock.with_read(|entries| entries.get(key))
    }

    fn contains_key(&self, key: K) -> bool {
        self.lock.with_read(|entries| entries.contains_key(key))
    }

    fn len(&self) -> i64 {
        self.lock.with_read(|entries| entries.len())
    }

    fn is_empty(&self) -> bool {
        self.lock.with_read(|entries| entries.is_empty())
    }

    fn remove(&self, key: K) -> Option<V> {
        let mut removed = None
        let _ = self.lock.with_write(|mut entries| {
            removed = entries.remove(key)
            entries
        })
        removed
    }

    fn keys(&self) -> Vec<K> {
        self.lock.with_read(|entries| entries.keys())
    }

    fn update(&self, key: K, f: Fn(V) -> V) -> Option<V> {
        let mut written = None
        let _ = self.lock.with_write(|mut entries| {
            if let Some(value) = entries.get(key) {
                let next = f(value)
                entries.insert(key, next)
                written = Some(next)
            }
            entries
        })
        written
    }
}
";

const SYNC_POOL_WRAPPERS: &str = r"
struct __gos_sync_PoolShards<T> {
    puts: Vec<Sender<T>>
    gets: Vec<Receiver<T>>
}

struct __gos_sync_Pool<T> {
    shards: Frozen<__gos_sync_PoolShards<T>>
}

impl<T> __gos_sync_Pool<T> {
    fn new() -> __gos_sync_Pool<T> {
        let mut puts = #[]
        let mut gets = #[]
        for _ in 0..runtime::max_procs().max(1) {
            let tx, rx = sync::channel_unbounded()
            puts.push(tx)
            gets.push(rx)
        }
        __gos_sync_Pool { shards: Frozen::new(__gos_sync_PoolShards { puts: puts, gets: gets }) }
    }

    fn get(&self) -> Option<T> {
        let shards = self.shards.gets.len()
        let home = runtime::worker_index() % shards
        for step in 0..shards {
            if let Some(value) = self.shards.gets[(home + step) % shards].try_recv() {
                return Some(value)
            }
        }
        None
    }

    fn put(&self, value: T) {
        let shards = self.shards.puts.len()
        self.shards.puts[runtime::worker_index() % shards].send(value)
    }
}
";

const TIME_CIVIL_WRAPPERS: &str = r#"
struct __gos_time_CivilTime { year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64, nanosecond: i64 = 0, offset_seconds: i64 = 0, weekday: i64 = 0 }
enum __gos_time_CivilResolution { Unique(i64), Gap, Fold(i64, i64) }
struct __gos_time_Location { spec: String }
impl __gos_time_Location {
    fn lookup(name: String) -> Result<__gos_time_Location, errors::Error> {
        __gos_time_register_zones_raw(__gos_time_zone_data())?
        Ok(__gos_time_Location { spec: __gos_time_location_raw(name)? })
    }
    fn utc() -> __gos_time_Location { __gos_time_Location { spec: "UTC" } }
    fn local() -> __gos_time_Location {
        let _ = __gos_time_register_zones_raw(__gos_time_zone_data())
        match __gos_time_location_raw("Local") {
            Ok(spec) => __gos_time_Location { spec: spec }
            Err(_) => __gos_time_Location { spec: "UTC" }
        }
    }
    fn fixed(offset_seconds: i64) -> Result<__gos_time_Location, errors::Error> {
        Ok(__gos_time_Location { spec: __gos_time_fixed_location_raw(offset_seconds)? })
    }
    fn name(&self) -> String { self.spec }
    fn civil(&self, unix_ms: i64) -> Result<__gos_time_CivilTime, errors::Error> {
        let year, month, day, hour, minute, second, nano, offset, weekday = __gos_time_civil_raw(unix_ms, self.spec)?
        Ok(__gos_time_CivilTime { year: year, month: month, day: day, hour: hour, minute: minute, second: second, nanosecond: nano, offset_seconds: offset, weekday: weekday })
    }
    fn resolve(&self, civil: __gos_time_CivilTime) -> Result<__gos_time_CivilResolution, errors::Error> {
        let kind, earlier, later = __gos_time_resolve_raw(self.spec, civil.year, civil.month, civil.day, civil.hour, civil.minute, civil.second, civil.nanosecond)?
        if kind == 0 { Ok(__gos_time_CivilResolution::Gap) }
        else if kind == 1 { Ok(__gos_time_CivilResolution::Unique(earlier)) }
        else { Ok(__gos_time_CivilResolution::Fold(earlier, later)) }
    }
}
fn __gos_time_format_in(layout: String, unix_ms: i64, location: __gos_time_Location) -> Result<String, errors::Error> {
    __gos_time_format_in_raw(layout, unix_ms, location.spec)
}
fn __gos_time_add_date(unix_ms: i64, location: __gos_time_Location, years: i64, months: i64, days: i64) -> Result<i64, errors::Error> {
    __gos_time_add_date_raw(unix_ms, location.spec, years, months, days)
}
"#;

/// `time::Time`: a wall-clock instant in nanoseconds since the Unix epoch
/// together with the location it is read in. Arithmetic takes a
/// `Duration`, two instants subtract to one, and RFC 3339 text keeps the
/// offset it was written with. Written over the civil-time wrappers, so
/// every tier runs the same code.
const TIME_TIME_WRAPPERS: &str = r#"
struct __gos_time_Time { unix_ns: i64, location: __gos_time_Location }
fn __gos_time_floor_div(n: i64, d: i64) -> i64 {
    if n >= 0 { n / d } else { 0 - ((0 - n + d - 1) / d) }
}
fn __gos_time_days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year }
    let era = __gos_time_floor_div(y, 400)
    let yoe = y - era * 400
    let mp = (month + 9) % 12
    let doy = (153 * mp + 2) / 5 + day - 1
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy
    era * 146097 + doe - 719468
}
fn __gos_time_digits(text: String, at: i64, count: i64) -> Result<i64, errors::Error> {
    let mut value = 0
    let mut i = 0
    while i < count {
        let b = text.byte_at(at + i)
        if b < 48 || b > 57 {
            return Err(errors::new(format("time::Time::parse_rfc3339: expected a digit at byte {} of `{}`", at + i, text)))
        }
        value = value * 10 + (b - 48)
        i += 1
    }
    Ok(value)
}
fn __gos_time_days_in_month(year: i64, month: i64) -> i64 {
    if month == 2 {
        if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 { 29 } else { 28 }
    } else if month == 4 || month == 6 || month == 9 || month == 11 {
        30
    } else {
        31
    }
}
impl __gos_time_Time {
    fn now() -> __gos_time_Time {
        __gos_time_Time { unix_ns: time::now_nanos(), location: __gos_time_Location::utc() }
    }
    fn from_unix(secs: i64) -> __gos_time_Time {
        __gos_time_Time { unix_ns: secs * 1000000000, location: __gos_time_Location::utc() }
    }
    fn from_unix_ms(ms: i64) -> __gos_time_Time {
        __gos_time_Time { unix_ns: ms * 1000000, location: __gos_time_Location::utc() }
    }
    fn from_unix_nanos(ns: i64) -> __gos_time_Time {
        __gos_time_Time { unix_ns: ns, location: __gos_time_Location::utc() }
    }
    fn unix(&self) -> i64 { __gos_time_floor_div(self.unix_ns, 1000000000) }
    fn unix_ms(&self) -> i64 { __gos_time_floor_div(self.unix_ns, 1000000) }
    fn unix_nanos(&self) -> i64 { self.unix_ns }
    fn location(&self) -> __gos_time_Location { self.location }
    fn in_location(&self, location: __gos_time_Location) -> __gos_time_Time {
        __gos_time_Time { unix_ns: self.unix_ns, location: location }
    }
    fn utc(&self) -> __gos_time_Time {
        __gos_time_Time { unix_ns: self.unix_ns, location: __gos_time_Location::utc() }
    }
    fn add_date(&self, years: i64, months: i64, days: i64) -> Result<__gos_time_Time, errors::Error> {
        let ms = __gos_time_floor_div(self.unix_ns, 1000000)
        let moved = __gos_time_add_date_raw(ms, self.location.spec, years, months, days)?
        Ok(__gos_time_Time { unix_ns: moved * 1000000 + (self.unix_ns - ms * 1000000), location: self.location })
    }
    fn civil(&self) -> Result<__gos_time_CivilTime, errors::Error> {
        let mut c = self.location.civil(self.unix_ms())?
        c.nanosecond = self.unix_ns - __gos_time_floor_div(self.unix_ns, 1000000000) * 1000000000
        Ok(c)
    }
    fn duration_since(&self, earlier: __gos_time_Time) -> time::Duration {
        time::Duration::from_nanos(self.unix_ns - earlier.unix_ns)
    }
    fn before(&self, other: __gos_time_Time) -> bool { self.unix_ns < other.unix_ns }
    fn after(&self, other: __gos_time_Time) -> bool { self.unix_ns > other.unix_ns }
    fn eq(&self, other: __gos_time_Time) -> bool { self.unix_ns == other.unix_ns }
    fn cmp(&self, other: __gos_time_Time) -> i64 {
        if self.unix_ns < other.unix_ns { -1 } else if self.unix_ns > other.unix_ns { 1 } else { 0 }
    }
    fn parse_rfc3339(text: String) -> Result<__gos_time_Time, errors::Error> {
        let n = text.byte_len()
        if n < 20 {
            return Err(errors::new(format("time::Time::parse_rfc3339: `{}` is too short for RFC 3339", text)))
        }
        let year = __gos_time_digits(text, 0, 4)?
        let month = __gos_time_digits(text, 5, 2)?
        let day = __gos_time_digits(text, 8, 2)?
        let hour = __gos_time_digits(text, 11, 2)?
        let minute = __gos_time_digits(text, 14, 2)?
        let second = __gos_time_digits(text, 17, 2)?
        let t = text.byte_at(10)
        if text.byte_at(4) != 45 || text.byte_at(7) != 45 || (t != 84 && t != 116 && t != 32) || text.byte_at(13) != 58 || text.byte_at(16) != 58 {
            return Err(errors::new(format("time::Time::parse_rfc3339: `{}` is not `YYYY-MM-DDTHH:MM:SS`", text)))
        }
        if month < 1 || month > 12 || day < 1 || day > __gos_time_days_in_month(year, month) || hour > 23 || minute > 59 || second > 59 {
            return Err(errors::new(format("time::Time::parse_rfc3339: `{}` names no calendar instant", text)))
        }
        let mut at = 19
        let mut nanos = 0
        if at < n && text.byte_at(at) == 46 {
            at += 1
            let mut digits = 0
            while at < n && text.byte_at(at) >= 48 && text.byte_at(at) <= 57 {
                if digits < 9 {
                    nanos = nanos * 10 + (text.byte_at(at) - 48)
                    digits += 1
                }
                at += 1
            }
            if digits == 0 {
                return Err(errors::new(format("time::Time::parse_rfc3339: `{}` has an empty fraction", text)))
            }
            while digits < 9 {
                nanos *= 10
                digits += 1
            }
        }
        if at >= n {
            return Err(errors::new(format("time::Time::parse_rfc3339: `{}` has no offset", text)))
        }
        let zone = text.byte_at(at)
        let mut offset = 0
        let mut utc = false
        if zone == 90 || zone == 122 {
            utc = true
            at += 1
        } else if (zone == 43 || zone == 45) && at + 6 == n && text.byte_at(at + 3) == 58 {
            let oh = __gos_time_digits(text, at + 1, 2)?
            let om = __gos_time_digits(text, at + 4, 2)?
            if oh > 23 || om > 59 {
                return Err(errors::new(format("time::Time::parse_rfc3339: `{}` has an offset out of range", text)))
            }
            offset = oh * 3600 + om * 60
            if zone == 45 {
                offset = 0 - offset
            }
            at += 6
        } else {
            return Err(errors::new(format("time::Time::parse_rfc3339: `{}` has no valid offset", text)))
        }
        if at != n {
            return Err(errors::new(format("time::Time::parse_rfc3339: `{}` has text after the offset", text)))
        }
        let days = __gos_time_days_from_civil(year, month, day)
        let secs = days * 86400 + hour * 3600 + minute * 60 + second - offset
        let location = if utc { __gos_time_Location::utc() } else { __gos_time_Location::fixed(offset)? }
        Ok(__gos_time_Time { unix_ns: secs * 1000000000 + nanos, location: location })
    }
    fn format_rfc3339(&self) -> Result<String, errors::Error> {
        __gos_time_format_rfc3339_raw(self.unix_ns, self.location.spec)
    }
    fn format(&self, layout: String) -> Result<String, errors::Error> {
        __gos_time_strftime_raw(self.unix_ns, self.location.spec, layout)
    }
}
fn __gos_time_parse(layout: String, text: String, location: Option<__gos_time_Location> = None) -> Result<__gos_time_Time, errors::Error> {
    __gos_time_register_zones_raw(__gos_time_zone_data())?
    let spec = match location {
        Some(at) => at.spec,
        None => "",
    }
    let ns, at = __gos_time_strptime_raw(layout, text, spec)?
    Ok(__gos_time_Time { unix_ns: ns, location: __gos_time_Location { spec: at } })
}
impl Add<time::Duration> for __gos_time_Time {
    fn add(self, d: time::Duration) -> __gos_time_Time {
        __gos_time_Time { unix_ns: self.unix_ns + d.as_nanos(), location: self.location }
    }
}
impl Sub<time::Duration> for __gos_time_Time {
    fn sub(self, d: time::Duration) -> __gos_time_Time {
        __gos_time_Time { unix_ns: self.unix_ns - d.as_nanos(), location: self.location }
    }
}
impl Sub for __gos_time_Time {
    type Output = time::Duration
    fn sub(self, other: __gos_time_Time) -> time::Duration {
        time::Duration::from_nanos(self.unix_ns - other.unix_ns)
    }
}
impl Display for __gos_time_Time {
    fn fmt(&self) -> String {
        match self.format_rfc3339() {
            Ok(text) => text,
            Err(_) => format("{}ns", self.unix_ns),
        }
    }
}
impl Debug for __gos_time_Time {
    fn fmt(&self) -> String {
        match self.format_rfc3339() {
            Ok(text) => format("Time({})", text),
            Err(_) => format("Time({}ns)", self.unix_ns),
        }
    }
}
"#;

/// Real-struct + wrapper source for `std::crypto::x509`.
const X509_WRAPPERS: &str = r"
struct __gos_x509_CertInfo { subject: String, issuer: String, serial: Vec<u8>, not_before_unix: i64, not_after_unix: i64, san_dns: Vec<String>, sha256: Vec<u8> }
fn __gos_x509_parse_pem(s: String) -> Result<__gos_x509_CertInfo, errors::Error> {
    let subject, issuer, serial, nb, na, san, sha = __gos_x509_parse_pem_raw(s)?
    Ok(__gos_x509_CertInfo { subject: subject, issuer: issuer, serial: serial, not_before_unix: nb, not_after_unix: na, san_dns: san, sha256: sha })
}
struct __gos_x509_Extension { oid: String, critical: bool, value: Vec<u8> }
struct __gos_x509_ExtensionWire { oid: String, critical: bool, value: String }
fn __gos_x509_extensions_text(extensions: Vec<__gos_x509_Extension>) -> Result<String, errors::Error> {
    let mut wire: Vec<__gos_x509_ExtensionWire> = #[]
    for ext in extensions {
        wire.push(__gos_x509_ExtensionWire { oid: ext.oid, critical: ext.critical, value: hex::encode(ext.value) })
    }
    json::encode(wire)
}
fn __gos_x509_self_signed(common_name: String, dns_names: Vec<String>, days: i64 = 365, is_ca: bool = false, client: bool = false, extensions: Vec<__gos_x509_Extension> = #[]) -> Result<(String, String), errors::Error> {
    let cert, key = __gos_x509_self_signed_raw(common_name, dns_names, days, is_ca, client, __gos_x509_extensions_text(extensions)?)?
    Ok((cert, key))
}
fn __gos_x509_issue(ca_cert_pem: String, ca_key_pem: String, common_name: String, dns_names: Vec<String>, days: i64 = 365, is_ca: bool = false, client: bool = false, extensions: Vec<__gos_x509_Extension> = #[]) -> Result<(String, String), errors::Error> {
    let cert, key = __gos_x509_issue_raw(ca_cert_pem, ca_key_pem, common_name, dns_names, days, is_ca, client, __gos_x509_extensions_text(extensions)?)?
    Ok((cert, key))
}
fn __gos_x509_extensions(cert_pem: String) -> Result<Vec<__gos_x509_Extension>, errors::Error> {
    let wire = json::decode::<Vec<__gos_x509_ExtensionWire>>(__gos_x509_extensions_raw(cert_pem)?)?
    let mut out: Vec<__gos_x509_Extension> = #[]
    for w in wire {
        out.push(__gos_x509_Extension { oid: w.oid, critical: w.critical, value: hex::decode(w.value)? })
    }
    Ok(out)
}
";

/// Real-struct + wrapper source for `std::fs::metadata`. Folds the
/// leaf intrinsic's 6-tuple into a real `Metadata` struct so
/// `fs::metadata(p).size` / `.is_file` lower natively on every tier.
/// Field order MUST match the VM's `fs::Metadata` (see
/// `builtin_fs_metadata`).
const FS_METADATA_WRAPPERS: &str = r"
struct __gos_fs_Metadata { size: i64, is_file: bool, is_dir: bool, is_symlink: bool, readonly: bool, modified_unix_ms: i64 }
fn __gos_fs_metadata(path: String) -> Result<__gos_fs_Metadata, errors::Error> {
    let size, is_file, is_dir, is_symlink, readonly, modified = __gos_fs_metadata_raw(path)?
    Ok(__gos_fs_Metadata { size: size, is_file: is_file, is_dir: is_dir, is_symlink: is_symlink, readonly: readonly, modified_unix_ms: modified })
}
";

/// `std::fs::temp_dir` and `std::fs::temp_file`, whose `parent` defaults to
/// the system temporary root. The leaves read an empty parent as that root,
/// as Go's `os.MkdirTemp` and `os.CreateTemp` read an empty directory.
const FS_TEMP_DIR_WRAPPERS: &str = r#"
fn __gos_fs_temp_dir(prefix: String, parent: Option<String> = None) -> Result<String, errors::Error> {
    __gos_fs_temp_dir_raw(prefix, parent.unwrap_or(""))
}

fn __gos_fs_temp_file(prefix: String, parent: Option<String> = None) -> Result<(fs::File, String), errors::Error> {
    let file, path = __gos_fs_temp_file_raw(prefix, parent.unwrap_or(""))?
    Ok((file, path))
}
"#;

/// Real-struct + wrapper source for `std::fs::read_dir`. The leaf answers
/// each entry as a tuple its vec owns; the wrapper folds them into
/// `DirInfo` structs, so every field reads through ordinary ownership on
/// every tier. Field order matches the VM's `fs::DirInfo`.
const FS_DIR_WRAPPERS: &str = r"
struct __gos_fs_DirInfo { name: String, path: String, is_file: bool, is_dir: bool, is_symlink: bool, size: i64, modified_ms: i64 }
fn __gos_fs_read_dir(path: String) -> Result<Vec<__gos_fs_DirInfo>, errors::Error> {
    let raws = __gos_fs_read_dir_raw(path)?
    let mut out: Vec<__gos_fs_DirInfo> = Vec::from([])
    for r in raws {
        out.push(__gos_fs_DirInfo { name: r.0, path: r.1, is_file: r.2, is_dir: r.3, is_symlink: r.4, size: r.5, modified_ms: r.6 })
    }
    Ok(out)
}
fn __gos_fs_walk_dir(root: String, visit: Fn(__gos_fs_DirInfo) -> Result<(), errors::Error>) -> Result<(), errors::Error> {
    __gos_fs_walk_dir_raw(root, |r: (String, String, bool, bool, bool, i64, i64)| visit(__gos_fs_DirInfo { name: r.0, path: r.1, is_file: r.2, is_dir: r.3, is_symlink: r.4, size: r.5, modified_ms: r.6 }))
}
";

/// Spellings that reach the civil-time wrappers.
const TIME_CIVIL_MARKERS: &[&str] = &[
    "time::Location",
    "time::CivilTime",
    "time::CivilResolution",
    "time::format_in",
    "time::add_date",
];

/// Spellings that reach the `fs` directory wrappers, including the older
/// `path::walk`.
const FS_DIR_MARKERS: &[&str] = &["fs::read_dir", "fs::walk_dir", "fs::DirInfo", "path::walk"];

/// `std::ffi`: the C type names, chosen per target, and the C string
/// conversions, written in Gossamer so every tier runs the same code.
const FFI_WRAPPERS: &str = r#"
#[cfg(all(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd"), any(target_arch = "aarch64", target_arch = "riscv64")))]
type __gos_ffi_c_char = u8
#[cfg(not(all(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd"), any(target_arch = "aarch64", target_arch = "riscv64"))))]
type __gos_ffi_c_char = i8
type __gos_ffi_c_schar = i8
type __gos_ffi_c_uchar = u8
type __gos_ffi_c_short = i16
type __gos_ffi_c_ushort = u16
type __gos_ffi_c_int = i32
type __gos_ffi_c_uint = u32
#[cfg(windows)]
type __gos_ffi_c_long = i32
#[cfg(not(windows))]
type __gos_ffi_c_long = i64
#[cfg(windows)]
type __gos_ffi_c_ulong = u32
#[cfg(not(windows))]
type __gos_ffi_c_ulong = u64
type __gos_ffi_c_longlong = i64
type __gos_ffi_c_ulonglong = u64
type __gos_ffi_size_t = usize
type __gos_ffi_ssize_t = isize
type __gos_ffi_c_float = f32
type __gos_ffi_c_double = f64

fn __gos_ffi_cstring(text: String) -> Result<Vec<u8>, errors::Error> {
    let mut bytes = text.bytes()
    for byte in bytes {
        if byte == 0 {
            return Err(errors::new("ffi::cstring: the string holds a NUL byte"))
        }
    }
    bytes.push(0)
    Ok(bytes)
}

fn __gos_ffi_from_cstr(bytes: [u8]) -> Result<String, errors::Error> {
    let mut end = 0
    while end < bytes.len() && bytes[end] != 0 {
        end += 1
    }
    String::from_utf8(bytes[0..end]).map_err(|e| errors::wrap(e, "ffi::from_cstr"))
}

#[__gos_foreign_type]
struct __gos_ffi_c_void

struct __gos_ffi_Ptr<T> { __addr: u64 }

impl<T> __gos_ffi_Ptr<T> {
    fn cast<U>(self) -> __gos_ffi_Ptr<U> {
        unsafe { __gos_ffi_Ptr { __addr: self.__addr } }
    }

    fn address(self) -> u64 {
        self.__addr
    }

    fn null() -> __gos_ffi_Ptr<T> {
        unsafe { __gos_ffi_Ptr { __addr: 0 } }
    }

    fn is_null(self) -> bool {
        self.__addr == 0
    }

    fn from_address(addr: u64) -> Option<__gos_ffi_Ptr<T>> {
        if addr == 0 {
            None
        } else {
            Some(unsafe { __gos_ffi_Ptr { __addr: addr } })
        }
    }

    fn fmt(&self) -> String {
        f"Ptr(0x{self.__addr:x})"
    }

    fn to_string(&self) -> String {
        f"Ptr(0x{self.__addr:x})"
    }

    fn eq(&self, other: __gos_ffi_Ptr<T>) -> bool {
        self.__addr == other.__addr
    }
}


unsafe extern "C" {
    fn gos_rt_ffi_read(dst: &mut [u8], src: u64, len: u64)
    fn gos_rt_ffi_write(dst: u64, src: [u8], len: u64)
    fn gos_rt_ffi_strlen(src: u64) -> u64
    fn gos_rt_ffi_free(addr: u64)
}

fn __gos_ffi_read<T>(p: __gos_ffi_Ptr<T>) -> T {
    panic("ffi::read is lowered at its call site")
}

fn __gos_ffi_read_at<T>(p: __gos_ffi_Ptr<T>, index: i64) -> T {
    panic("ffi::read_at is lowered at its call site")
}

fn __gos_ffi_write<T>(p: __gos_ffi_Ptr<T>, value: T) {
    panic("ffi::write is lowered at its call site")
}

fn __gos_ffi_write_at<T>(p: __gos_ffi_Ptr<T>, index: i64, value: T) {
    panic("ffi::write_at is lowered at its call site")
}

fn __gos_ffi_alloc<T>(count: i64) -> __gos_ffi_Ptr<T> {
    panic("ffi::alloc is lowered at its call site")
}

fn __gos_ffi_size_of<T>() -> i64 {
    panic("ffi::size_of is lowered at its call site")
}

fn __gos_ffi_align_of<T>() -> i64 {
    panic("ffi::align_of is lowered at its call site")
}

fn __gos_ffi_offset_of<T>(field: String) -> i64 {
    panic("ffi::offset_of is lowered at its call site")
}

fn __gos_ffi_addr_of<T>(symbol: T) -> __gos_ffi_Ptr<T> {
    panic("ffi::addr_of is lowered at its call site")
}

fn __gos_ffi_atomic_load<T>(p: __gos_ffi_Ptr<T>) -> T {
    panic("ffi::atomic_load is lowered at its call site")
}

fn __gos_ffi_atomic_store<T>(p: __gos_ffi_Ptr<T>, value: T) {
    panic("ffi::atomic_store is lowered at its call site")
}

fn __gos_ffi_atomic_swap<T>(p: __gos_ffi_Ptr<T>, value: T) -> T {
    panic("ffi::atomic_swap is lowered at its call site")
}

fn __gos_ffi_atomic_compare_exchange<T>(p: __gos_ffi_Ptr<T>, current: T, new: T) -> Result<T, T> {
    panic("ffi::atomic_compare_exchange is lowered at its call site")
}

fn __gos_ffi_atomic_fetch_add<T>(p: __gos_ffi_Ptr<T>, value: T) -> T {
    panic("ffi::atomic_fetch_add is lowered at its call site")
}

fn __gos_ffi_atomic_fetch_sub<T>(p: __gos_ffi_Ptr<T>, value: T) -> T {
    panic("ffi::atomic_fetch_sub is lowered at its call site")
}

fn __gos_ffi_atomic_fetch_and<T>(p: __gos_ffi_Ptr<T>, value: T) -> T {
    panic("ffi::atomic_fetch_and is lowered at its call site")
}

fn __gos_ffi_atomic_fetch_or<T>(p: __gos_ffi_Ptr<T>, value: T) -> T {
    panic("ffi::atomic_fetch_or is lowered at its call site")
}

fn __gos_ffi_atomic_fetch_xor<T>(p: __gos_ffi_Ptr<T>, value: T) -> T {
    panic("ffi::atomic_fetch_xor is lowered at its call site")
}

struct __gos_ffi_View<T> { __addr: u64, __len: i64 }

impl<T> __gos_ffi_View<T> {
    fn new(p: __gos_ffi_Ptr<T>, len: i64) -> __gos_ffi_View<T> {
        unsafe { __gos_ffi_View { __addr: p.__addr, __len: len } }
    }

    fn len(&self) -> i64 {
        self.__len
    }

    fn is_empty(&self) -> bool {
        self.__len == 0
    }

    fn ptr(&self) -> __gos_ffi_Ptr<T> {
        unsafe { __gos_ffi_Ptr { __addr: self.__addr } }
    }

    fn get(&self, index: i64) -> T {
        panic("ffi::View::get is lowered at its call site")
    }

    fn index(&self, index: i64) -> T {
        panic("ffi::View indexing is lowered at its call site")
    }

    fn set(&self, index: i64, value: T) {
        panic("ffi::View::set is lowered at its call site")
    }

    fn slice(&self, lo: i64, hi: i64) -> __gos_ffi_View<T> {
        panic("ffi::View::slice is lowered at its call site")
    }

    fn to_vec(&self) -> Vec<T> {
        panic("ffi::View::to_vec is lowered at its call site")
    }

    fn copy_from(&self, values: [T]) {
        panic("ffi::View::copy_from is lowered at its call site")
    }

    fn fill(&self, value: T) {
        panic("ffi::View::fill is lowered at its call site")
    }

    fn fmt(&self) -> String {
        f"View(0x{self.__addr:x}, {self.__len})"
    }

    fn to_string(&self) -> String {
        f"View(0x{self.__addr:x}, {self.__len})"
    }

    fn eq(&self, other: __gos_ffi_View<T>) -> bool {
        self.__addr == other.__addr && self.__len == other.__len
    }
}

struct __gos_ffi_Union<M> { __bytes: [u8; 0] }

impl<M> __gos_ffi_Union<M> {
    fn new<T>(value: T) -> __gos_ffi_Union<M> {
        panic("ffi::Union::new is lowered at its call site")
    }

    fn zeroed() -> __gos_ffi_Union<M> {
        panic("ffi::Union::zeroed is lowered at its call site")
    }

    fn get<T>(self) -> T {
        panic("ffi::Union::get is lowered at its call site")
    }

    fn set<T>(&mut self, value: T) {
        panic("ffi::Union::set is lowered at its call site")
    }
}

fn __gos_ffi_free<T>(p: __gos_ffi_Ptr<T>) {
    unsafe { gos_rt_ffi_free(p.__addr) }
}

fn __gos_ffi_read_bytes(p: __gos_ffi_Ptr<u8>, len: i64) -> Vec<u8> {
    let mut out = #[0u8; len]
    unsafe { gos_rt_ffi_read(&mut out, p.__addr, len as u64) }
    out
}

fn __gos_ffi_read_cstr(p: __gos_ffi_Ptr<u8>) -> Result<String, errors::Error> {
    let len = unsafe { gos_rt_ffi_strlen(p.__addr) } as i64
    let bytes = unsafe { __gos_ffi_read_bytes(p, len) }
    String::from_utf8(bytes).map_err(|e| errors::wrap(e, "ffi::read_cstr"))
}

fn __gos_ffi_write_bytes(p: __gos_ffi_Ptr<u8>, bytes: [u8]) {
    unsafe { gos_rt_ffi_write(p.__addr, bytes, bytes.len() as u64) }
}

fn __gos_ffi_to_c_bytes(bytes: [u8]) -> __gos_ffi_Ptr<u8> {
    let copy: __gos_ffi_Ptr<u8> = unsafe { __gos_ffi_alloc(bytes.len()) }
    unsafe { __gos_ffi_write_bytes(copy, bytes) }
    copy
}

fn __gos_ffi_fn_addr<F>(f: F) -> __gos_ffi_Ptr<__gos_ffi_c_void> {
    panic("ffi::fn_addr is lowered at its call site")
}

fn __gos_ffi_fn_from_ptr<F>(p: __gos_ffi_Ptr<__gos_ffi_c_void>) -> F {
    panic("ffi::fn_from_ptr is lowered at its call site")
}

struct __gos_ffi_Handle<T> { __id: u64 }

impl<T> __gos_ffi_Handle<T> {
    fn new(value: T) -> __gos_ffi_Handle<T> {
        panic("ffi::Handle::new is lowered at its call site")
    }

    fn from_ptr(p: __gos_ffi_Ptr<__gos_ffi_c_void>) -> __gos_ffi_Handle<T> {
        unsafe { __gos_ffi_Handle { __id: p.__addr } }
    }

    fn as_ptr(self) -> __gos_ffi_Ptr<__gos_ffi_c_void> {
        unsafe { __gos_ffi_Ptr { __addr: self.__id } }
    }

    fn get(self) -> T {
        panic("ffi::Handle::get is lowered at its call site")
    }

    fn set(self, value: T) {
        panic("ffi::Handle::set is lowered at its call site")
    }

    fn update(self, f: Fn(&mut T)) {
        panic("ffi::Handle::update is lowered at its call site")
    }

    fn take(self) -> T {
        panic("ffi::Handle::take is lowered at its call site")
    }

    fn release(self) {
        panic("ffi::Handle::release is lowered at its call site")
    }

    fn fmt(&self) -> String {
        f"Handle({self.__id})"
    }

    fn to_string(&self) -> String {
        f"Handle({self.__id})"
    }

    fn eq(&self, other: __gos_ffi_Handle<T>) -> bool {
        self.__id == other.__id
    }
}
"#;

/// `std::os::fd`: what names a descriptor, and waiting for one to be
/// readable or writable over the runtime's `__gos_fd_wait_raw` leaf.
///
/// A call that needs the OS descriptor takes the handle it belongs to, an
/// `fs::File`, so the file stays open while the call uses it; a bare integer
/// names only a standard stream. A descriptor read off a file and passed on
/// its own would name whatever the OS reused it for once the file closed.
///
/// A descriptor foreign code answers as an integer is owned through
/// `fs::File::from_raw`, which closes it with the file, or lent through
/// `fd::Borrowed`, which never closes it: whoever answered it keeps it open.
const FD_WRAPPERS: &str = r"
trait __gos_fd_Descriptor {
    fn raw_descriptor(&self) -> i64
    fn keep_open(&self) -> Fn() -> ()
}

impl __gos_fd_Descriptor for i64 {
    fn raw_descriptor(&self) -> i64 {
        if *self >= 0 && *self <= 2 { *self } else { -1 }
    }

    fn keep_open(&self) -> Fn() -> () {
        || ()
    }
}

struct __gos_fd_Borrowed {
    __raw: i64
}

impl __gos_fd_Borrowed {
    fn from_raw(raw: i64) -> __gos_fd_Borrowed {
        __gos_fd_Borrowed { __raw: raw }
    }

    fn raw(&self) -> i64 {
        self.__raw
    }
}

impl __gos_fd_Descriptor for __gos_fd_Borrowed {
    fn raw_descriptor(&self) -> i64 {
        if self.__raw >= 0 { self.__raw } else { -1 }
    }

    fn keep_open(&self) -> Fn() -> () {
        || ()
    }
}
";

/// The `os::fd::Descriptor` impl for `fs::File`, injected where the program
/// reaches `fs`: a program that never does holds no file to pass. The
/// closure `keep_open` answers captures the file, so whatever holds it keeps
/// the file open.
const FD_FILE_WRAPPERS: &str = r"
impl __gos_fd_Descriptor for fs::File {
    fn raw_descriptor(&self) -> i64 {
        self.fd().unwrap_or(-1)
    }

    fn keep_open(&self) -> Fn() -> () {
        let file = *self
        || {
            let _ = file
        }
    }
}
";

const FD_WAIT_WRAPPERS: &str = r#"
fn __gos_fd_no_descriptor(operation: String) -> errors::Error {
    errors::new(f"{operation}: the value holds no open descriptor (an integer names only a standard stream, 0, 1, or 2; pass an opened file as its fs::File, and a descriptor from foreign code as fs::File::from_raw or fd::Borrowed::from_raw)")
}

fn __gos_fd_wait_readable<D: __gos_fd_Descriptor>(fd: D, timeout_ms: i64) -> Result<bool, errors::Error> {
    let raw = fd.raw_descriptor()
    if raw < 0 {
        return Err(__gos_fd_no_descriptor("fd::wait_readable"))
    }
    let ready = __gos_fd_wait_raw(raw, 0, timeout_ms)?
    Ok(ready == 1)
}

fn __gos_fd_wait_writable<D: __gos_fd_Descriptor>(fd: D, timeout_ms: i64) -> Result<bool, errors::Error> {
    let raw = fd.raw_descriptor()
    if raw < 0 {
        return Err(__gos_fd_no_descriptor("fd::wait_writable"))
    }
    let ready = __gos_fd_wait_raw(raw, 1, timeout_ms)?
    Ok(ready == 1)
}
"#;

/// `std::os::signal` signal numbers, per target, for `signal::on`. Apple and the BSDs
/// share one numbering; Linux and Android share the other.
const SIGNAL_WRAPPERS: &str = r#"
const __gos_signal_SIGHUP: i64 = 1
const __gos_signal_SIGINT: i64 = 2
const __gos_signal_SIGQUIT: i64 = 3
const __gos_signal_SIGTERM: i64 = 15
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
const __gos_signal_SIGUSR1: i64 = 30
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd")))]
const __gos_signal_SIGUSR1: i64 = 10
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
const __gos_signal_SIGUSR2: i64 = 31
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd")))]
const __gos_signal_SIGUSR2: i64 = 12
const __gos_signal_SIGWINCH: i64 = 28
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
const __gos_signal_SIGTSTP: i64 = 18
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd")))]
const __gos_signal_SIGTSTP: i64 = 20
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
const __gos_signal_SIGCONT: i64 = 19
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd")))]
const __gos_signal_SIGCONT: i64 = 18
"#;

/// `std::term`: terminal detection, size, raw mode, and input, written in
/// Gossamer over the platform C library (termios on Linux and macOS, the
/// console API on Windows). Restoring raw mode is registered with
/// `runtime::at_exit`, so it happens on every way the program ends.
const TERM_WRAPPERS: &str = r#"
const __gos_term_STDIN: i64 = 0
const __gos_term_STDOUT: i64 = 1
const __gos_term_STDERR: i64 = 2

// The size `resized` last saw, packed as `cols << 32 | rows`; -1 before the
// first call. One word, so every goroutine swaps it whole.
static __gos_term_LAST_SIZE: sync::AtomicI64 = sync::AtomicI64::new(-1)

fn __gos_term_os_error(operation: String) -> errors::Error {
    errors::new(f"term::{operation}: os error {ffi::last_os_error()}")
}

fn __gos_term_is_terminal<D: __gos_fd_Descriptor>(stream: D) -> bool {
    let raw = stream.raw_descriptor()
    raw >= 0 && __gos_term_is_terminal_raw(raw)
}

fn __gos_term_size<D: __gos_fd_Descriptor>(fd: D = __gos_term_STDOUT) -> Result<(i64, i64), errors::Error> {
    let raw = fd.raw_descriptor()
    if raw < 0 {
        return Err(__gos_fd_no_descriptor("term::size"))
    }
    __gos_term_size_raw(raw)
}

fn __gos_term_enter_raw<D: __gos_fd_Descriptor>(fd: D = __gos_term_STDIN) -> Result<__gos_term_RawMode, errors::Error> {
    let raw = fd.raw_descriptor()
    if raw < 0 {
        return Err(__gos_fd_no_descriptor("term::enter_raw"))
    }
    __gos_term_enter_raw_on(raw, fd.keep_open())
}

fn __gos_term_read_input<D: __gos_fd_Descriptor>(timeout_ms: i64, fd: D = __gos_term_STDIN) -> Result<Vec<u8>, errors::Error> {
    let raw = fd.raw_descriptor()
    if raw < 0 {
        return Err(__gos_fd_no_descriptor("term::read_input"))
    }
    if __gos_fd_wait_raw(__gos_term_handle(raw), 0, timeout_ms)? != 1 {
        return Ok(#[])
    }
    __gos_term_read_ready(raw)
}

fn __gos_term_resized<D: __gos_fd_Descriptor>(fd: D = __gos_term_STDOUT) -> bool {
    let raw = fd.raw_descriptor()
    if raw < 0 {
        return false
    }
    let Ok(size) = __gos_term_size_raw(raw) else {
        return false
    }
    let cols, rows = size
    let packed = (cols << 32) | (rows & 0xFFFFFFFF)
    let previous = loop {
        let seen = __gos_term_LAST_SIZE.load()
        if __gos_term_LAST_SIZE.compare_exchange(seen, packed) {
            break seen
        }
    }
    previous >= 0 && previous != packed
}

// A terminal reads the line with echo, line editing, and signal keys off, and
// the mode comes back at every exit of the call, so Ctrl-C answers an `Err`
// rather than ending the program with echo still off. Input that is not a
// terminal is read up to its next newline, unchanged.
fn __gos_term_read_password<D: __gos_fd_Descriptor>(prompt: String = "", fd: D = __gos_term_STDIN) -> Result<String, errors::Error> {
    let raw = fd.raw_descriptor()
    if raw < 0 {
        return Err(__gos_fd_no_descriptor("term::read_password"))
    }
    eprint(prompt)
    if !__gos_term_is_terminal_raw(raw) {
        return __gos_term_read_secret(raw, false)
    }
    let mode = __gos_term_enter_quiet_on(raw, fd.keep_open())?
    defer mode.restore()
    defer eprintln("")
    __gos_term_read_secret(raw, true)
}

fn __gos_term_read_secret(raw: i64, interactive: bool) -> Result<String, errors::Error> {
    let mut bytes: Vec<u8> = #[]
    loop {
        if interactive {
            let _ = __gos_fd_wait_raw(__gos_term_handle(raw), 0, -1)?
        }
        let b = __gos_term_read_byte(raw)?
        if b < 0 {
            if bytes.is_empty() {
                return Err(errors::new("term::read_password: end of input"))
            }
            break
        }
        if b == 10 || (interactive && b == 13) {
            break
        }
        if interactive && b == 3 {
            return Err(errors::new("term::read_password: interrupted"))
        }
        if interactive && b == 4 {
            if bytes.is_empty() {
                return Err(errors::new("term::read_password: end of input"))
            }
            continue
        }
        if interactive && (b == 127 || b == 8) {
            while let Some(last) = bytes.pop() {
                if last & 0xC0 != 0x80 { break }
            }
            continue
        }
        if interactive && b == 21 {
            bytes.clear()
            continue
        }
        bytes.push(b as u8)
    }
    if bytes.last() == Some(13u8) {
        let _ = bytes.pop()
    }
    String::from_utf8(bytes)
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
type __gos_term_Flag = u32
#[cfg(target_os = "macos")]
type __gos_term_Flag = u64

#[repr(C)]
#[cfg(target_os = "linux")]
struct __gos_term_Termios {
    iflag: u32
    oflag: u32
    cflag: u32
    lflag: u32
    line: u8
    cc: [u8; 32]
    ispeed: u32
    ospeed: u32
}

#[cfg(target_os = "linux")]
fn __gos_term_blank_termios() -> __gos_term_Termios {
    __gos_term_Termios { iflag: 0, oflag: 0, cflag: 0, lflag: 0, line: 0, cc: [0u8; 32], ispeed: 0, ospeed: 0 }
}

#[repr(C)]
#[cfg(target_os = "macos")]
struct __gos_term_Termios {
    iflag: u64
    oflag: u64
    cflag: u64
    lflag: u64
    cc: [u8; 20]
    ispeed: u64
    ospeed: u64
}

#[cfg(target_os = "macos")]
fn __gos_term_blank_termios() -> __gos_term_Termios {
    __gos_term_Termios { iflag: 0, oflag: 0, cflag: 0, lflag: 0, cc: [0u8; 20], ispeed: 0, ospeed: 0 }
}

#[repr(C)]
#[cfg(target_os = "freebsd")]
struct __gos_term_Termios {
    iflag: u32
    oflag: u32
    cflag: u32
    lflag: u32
    cc: [u8; 20]
    ispeed: u32
    ospeed: u32
}

#[cfg(target_os = "freebsd")]
fn __gos_term_blank_termios() -> __gos_term_Termios {
    __gos_term_Termios { iflag: 0, oflag: 0, cflag: 0, lflag: 0, cc: [0u8; 20], ispeed: 0, ospeed: 0 }
}

#[cfg(target_os = "linux")]
const __gos_term_INPUT_RAW_OFF: u32 = 0x5eb
#[cfg(target_os = "linux")]
const __gos_term_LOCAL_RAW_OFF: u32 = 0x804b
#[cfg(target_os = "linux")]
const __gos_term_CSIZE_PARENB: u32 = 0x130
#[cfg(target_os = "linux")]
const __gos_term_CS8: u32 = 0x30
#[cfg(target_os = "linux")]
const __gos_term_VMIN: i64 = 6
#[cfg(target_os = "linux")]
const __gos_term_VTIME: i64 = 5
#[cfg(target_os = "linux")]
const __gos_term_TIOCGWINSZ: u64 = 0x5413

// macOS and FreeBSD share the BSD termios flag values; only the flag width differs.
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
const __gos_term_INPUT_RAW_OFF: __gos_term_Flag = 0x3eb
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
const __gos_term_LOCAL_RAW_OFF: __gos_term_Flag = 0x598
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
const __gos_term_CSIZE_PARENB: __gos_term_Flag = 0x1300
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
const __gos_term_CS8: __gos_term_Flag = 0x300
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
const __gos_term_VMIN: i64 = 16
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
const __gos_term_VTIME: i64 = 17
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
const __gos_term_TIOCGWINSZ: u64 = 0x40087468

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
const __gos_term_OPOST: __gos_term_Flag = 1
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
const __gos_term_TCSAFLUSH: i32 = 2

#[repr(C)]
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
struct __gos_term_Winsize {
    rows: u16
    cols: u16
    xpixel: u16
    ypixel: u16
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
unsafe extern "C" {
    #[link_name = "isatty"]
    fn __gos_term_isatty(fd: i32) -> i32
    #[link_name = "gos_rt_ffi_ioctl"]
    fn __gos_term_ioctl_winsize(fd: i32, request: u64, size: &mut __gos_term_Winsize) -> i32
    #[link_name = "read"]
    fn __gos_term_read(fd: i32, buf: &mut [u8], count: usize) -> isize
    #[link_name = "tcgetattr"]
    fn __gos_term_tcgetattr(fd: i32, attrs: &mut __gos_term_Termios) -> i32
    #[link_name = "tcsetattr"]
    fn __gos_term_tcsetattr(fd: i32, action: i32, attrs: &mut __gos_term_Termios) -> i32
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
struct __gos_term_RawMode {
    fd: i32
    saved: __gos_term_Termios
    held: Fn() -> ()
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
impl __gos_term_RawMode {
    fn restore(&self) {
        let mut saved = self.saved
        let _ = unsafe { __gos_term_tcsetattr(self.fd, __gos_term_TCSAFLUSH, &mut saved) }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
fn __gos_term_handle(fd: i64) -> i64 {
    fd
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
fn __gos_term_is_terminal_raw(stream: i64) -> bool {
    unsafe { __gos_term_isatty(stream as i32) } == 1
}

// A standard stream asked for its size falls back to the other two, so a
// program whose output is redirected still reads the terminal's size.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
fn __gos_term_size_raw(fd: i64) -> Result<(i64, i64), errors::Error> {
    let candidates = if fd < 3 { #[fd, 1, 0, 2] } else { #[fd] }
    for candidate in candidates {
        let mut size = __gos_term_Winsize { rows: 0, cols: 0, xpixel: 0, ypixel: 0 }
        if unsafe { __gos_term_ioctl_winsize(candidate as i32, __gos_term_TIOCGWINSZ, &mut size) } == 0 {
            return Ok((size.cols as i64, size.rows as i64))
        }
    }
    Err(__gos_term_os_error("size"))
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
fn __gos_term_enter_raw_on(fd: i64, held: Fn() -> ()) -> Result<__gos_term_RawMode, errors::Error> {
    let fd = fd as i32
    let mut saved = __gos_term_blank_termios()
    if unsafe { __gos_term_tcgetattr(fd, &mut saved) } != 0 {
        return Err(__gos_term_os_error("enter_raw"))
    }
    let mut attrs = saved
    attrs.iflag = attrs.iflag & !__gos_term_INPUT_RAW_OFF
    attrs.oflag = attrs.oflag & !__gos_term_OPOST
    attrs.lflag = attrs.lflag & !__gos_term_LOCAL_RAW_OFF
    attrs.cflag = (attrs.cflag & !__gos_term_CSIZE_PARENB) | __gos_term_CS8
    attrs.cc[__gos_term_VMIN] = 1
    attrs.cc[__gos_term_VTIME] = 0
    if unsafe { __gos_term_tcsetattr(fd, __gos_term_TCSAFLUSH, &mut attrs) } != 0 {
        return Err(__gos_term_os_error("enter_raw"))
    }
    let mode = __gos_term_RawMode { fd: fd, saved: saved, held: held }
    runtime::at_exit(|| mode.restore())
    Ok(mode)
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
fn __gos_term_read_ready(fd: i64) -> Result<Vec<u8>, errors::Error> {
    let mut buf = #[0u8; 4096]
    let n = unsafe { __gos_term_read(fd as i32, &mut buf, 4096) }
    if n < 0 {
        return Err(__gos_term_os_error("read_input"))
    }
    Ok(buf[0..n as i64])
}

// The byte read, or -1 at the end of the input. A read a signal interrupts
// before any byte arrives (EINTR) is made again.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
fn __gos_term_read_byte(fd: i64) -> Result<i64, errors::Error> {
    let mut buf = #[0u8]
    loop {
        let n = unsafe { __gos_term_read(fd as i32, &mut buf, 1) }
        if n == 1 { return Ok(buf[0] as i64) }
        if n == 0 { return Ok(-1) }
        if ffi::last_errno() != 4 {
            return Err(__gos_term_os_error("read_password"))
        }
    }
}

// Echo, line editing, and signal keys off; output processing stays on.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
fn __gos_term_enter_quiet_on(fd: i64, held: Fn() -> ()) -> Result<__gos_term_RawMode, errors::Error> {
    let fd = fd as i32
    let mut saved = __gos_term_blank_termios()
    if unsafe { __gos_term_tcgetattr(fd, &mut saved) } != 0 {
        return Err(__gos_term_os_error("read_password"))
    }
    let mut attrs = saved
    attrs.lflag = attrs.lflag & !__gos_term_LOCAL_RAW_OFF
    attrs.cc[__gos_term_VMIN] = 1
    attrs.cc[__gos_term_VTIME] = 0
    if unsafe { __gos_term_tcsetattr(fd, __gos_term_TCSAFLUSH, &mut attrs) } != 0 {
        return Err(__gos_term_os_error("read_password"))
    }
    Ok(__gos_term_RawMode { fd: fd, saved: saved, held: held })
}

#[repr(C)]
#[cfg(windows)]
struct __gos_term_ConsoleInfo {
    size_x: i16
    size_y: i16
    cursor_x: i16
    cursor_y: i16
    attributes: u16
    left: i16
    top: i16
    right: i16
    bottom: i16
    max_x: i16
    max_y: i16
}

#[cfg(windows)]
const __gos_term_ENABLE_PROCESSED_INPUT: u32 = 0x1
#[cfg(windows)]
const __gos_term_ENABLE_LINE_INPUT: u32 = 0x2
#[cfg(windows)]
const __gos_term_ENABLE_ECHO_INPUT: u32 = 0x4
#[cfg(windows)]
const __gos_term_ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x200
#[cfg(windows)]
const __gos_term_ENABLE_PROCESSED_OUTPUT: u32 = 0x1
#[cfg(windows)]
const __gos_term_ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x4

#[cfg(windows)]
unsafe extern "C" {
    #[link_name = "GetStdHandle"]
    fn __gos_term_GetStdHandle(which: u32) -> usize
    #[link_name = "GetConsoleMode"]
    fn __gos_term_GetConsoleMode(handle: usize, mode: &mut [u32]) -> i32
    #[link_name = "SetConsoleMode"]
    fn __gos_term_SetConsoleMode(handle: usize, mode: u32) -> i32
    #[link_name = "GetConsoleScreenBufferInfo"]
    fn __gos_term_GetConsoleScreenBufferInfo(handle: usize, info: &mut __gos_term_ConsoleInfo) -> i32
    #[link_name = "ReadFile"]
    fn __gos_term_ReadFile(handle: usize, buf: &mut [u8], count: u32, read: &mut [u32], overlapped: usize) -> i32
}

// 0, 1, and 2 name the standard handles; any other value is a handle the
// program opened, such as `CONIN$` (real handles are multiples of four).
#[cfg(windows)]
fn __gos_term_handle(fd: i64) -> i64 {
    let which: u32 = match fd {
        0 => 0xfffffff6,
        1 => 0xfffffff5,
        2 => 0xfffffff4,
        _ => return fd,
    }
    unsafe { __gos_term_GetStdHandle(which) } as% i64
}

#[cfg(windows)]
struct __gos_term_RawMode {
    input: usize
    input_mode: u32
    output_mode: Option<u32>
    held: Fn() -> ()
}

#[cfg(windows)]
impl __gos_term_RawMode {
    fn restore(&self) {
        let _ = unsafe { __gos_term_SetConsoleMode(self.input, self.input_mode) }
        if let Some(output_mode) = self.output_mode {
            let _ = unsafe { __gos_term_SetConsoleMode(__gos_term_handle(1) as% usize, output_mode) }
        }
    }
}

#[cfg(windows)]
fn __gos_term_is_terminal_raw(stream: i64) -> bool {
    let mut mode = #[0u32]
    unsafe { __gos_term_GetConsoleMode(__gos_term_handle(stream) as% usize, &mut mode) } != 0
}

#[cfg(windows)]
fn __gos_term_size_raw(fd: i64) -> Result<(i64, i64), errors::Error> {
    let mut info = __gos_term_ConsoleInfo { size_x: 0, size_y: 0, cursor_x: 0, cursor_y: 0, attributes: 0, left: 0, top: 0, right: 0, bottom: 0, max_x: 0, max_y: 0 }
    if unsafe { __gos_term_GetConsoleScreenBufferInfo(__gos_term_handle(fd) as% usize, &mut info) } == 0 {
        return Err(__gos_term_os_error("size"))
    }
    Ok(((info.right - info.left) as i64 + 1, (info.bottom - info.top) as i64 + 1))
}

// Standard output gains virtual-terminal processing when it is a console;
// output redirected elsewhere leaves only the input in raw mode.
#[cfg(windows)]
fn __gos_term_enter_raw_on(fd: i64, held: Fn() -> ()) -> Result<__gos_term_RawMode, errors::Error> {
    let input = __gos_term_handle(fd) as% usize
    let output = __gos_term_handle(1) as% usize
    let mut input_mode = #[0u32]
    if unsafe { __gos_term_GetConsoleMode(input, &mut input_mode) } == 0 {
        return Err(__gos_term_os_error("enter_raw"))
    }
    let raw_input = (input_mode[0] & !(__gos_term_ENABLE_PROCESSED_INPUT | __gos_term_ENABLE_LINE_INPUT | __gos_term_ENABLE_ECHO_INPUT)) | __gos_term_ENABLE_VIRTUAL_TERMINAL_INPUT
    if unsafe { __gos_term_SetConsoleMode(input, raw_input) } == 0 {
        return Err(__gos_term_os_error("enter_raw"))
    }
    let mut output_mode = #[0u32]
    let mut saved_output: Option<u32> = None
    if unsafe { __gos_term_GetConsoleMode(output, &mut output_mode) } != 0 {
        let raw_output = output_mode[0] | __gos_term_ENABLE_PROCESSED_OUTPUT | __gos_term_ENABLE_VIRTUAL_TERMINAL_PROCESSING
        if unsafe { __gos_term_SetConsoleMode(output, raw_output) } == 0 {
            let _ = unsafe { __gos_term_SetConsoleMode(input, input_mode[0]) }
            return Err(__gos_term_os_error("enter_raw"))
        }
        saved_output = Some(output_mode[0])
    }
    let mode = __gos_term_RawMode { input: input, input_mode: input_mode[0], output_mode: saved_output, held: held }
    runtime::at_exit(|| mode.restore())
    Ok(mode)
}

#[cfg(windows)]
fn __gos_term_read_ready(fd: i64) -> Result<Vec<u8>, errors::Error> {
    let mut buf = #[0u8; 4096]
    let mut read = #[0u32]
    if unsafe { __gos_term_ReadFile(__gos_term_handle(fd) as% usize, &mut buf, 4096, &mut read, 0) } == 0 {
        return Err(__gos_term_os_error("read_input"))
    }
    Ok(buf[0..read[0] as i64])
}

// The byte read, or -1 at the end of the input (a pipe whose writer closed).
#[cfg(windows)]
fn __gos_term_read_byte(fd: i64) -> Result<i64, errors::Error> {
    let mut buf = #[0u8]
    let mut read = #[0u32]
    if unsafe { __gos_term_ReadFile(__gos_term_handle(fd) as% usize, &mut buf, 1, &mut read, 0) } == 0 {
        if ffi::last_os_error() == 109 { return Ok(-1) }
        return Err(__gos_term_os_error("read_password"))
    }
    if read[0] == 0 { return Ok(-1) }
    Ok(buf[0] as i64)
}

// Echo, line input, and Ctrl-C processing off, so Ctrl-C arrives as a byte.
#[cfg(windows)]
fn __gos_term_enter_quiet_on(fd: i64, held: Fn() -> ()) -> Result<__gos_term_RawMode, errors::Error> {
    let input = __gos_term_handle(fd) as% usize
    let mut input_mode = #[0u32]
    if unsafe { __gos_term_GetConsoleMode(input, &mut input_mode) } == 0 {
        return Err(__gos_term_os_error("read_password"))
    }
    let quiet = input_mode[0] & !(__gos_term_ENABLE_PROCESSED_INPUT | __gos_term_ENABLE_LINE_INPUT | __gos_term_ENABLE_ECHO_INPUT)
    if unsafe { __gos_term_SetConsoleMode(input, quiet) } == 0 {
        return Err(__gos_term_os_error("read_password"))
    }
    Ok(__gos_term_RawMode { input: input, input_mode: input_mode[0], output_mode: None, held: held })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", windows)))]
struct __gos_term_RawMode {}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", windows)))]
impl __gos_term_RawMode {
    fn restore(&self) {
        ()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", windows)))]
fn __gos_term_is_terminal_raw(stream: i64) -> bool {
    false
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", windows)))]
fn __gos_term_size_raw(fd: i64) -> Result<(i64, i64), errors::Error> {
    Err(errors::new("term::size: this target has no terminal"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", windows)))]
fn __gos_term_enter_raw_on(fd: i64, held: Fn() -> ()) -> Result<__gos_term_RawMode, errors::Error> {
    Err(errors::new("term::enter_raw: this target has no terminal"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", windows)))]
fn __gos_term_handle(fd: i64) -> i64 {
    fd
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", windows)))]
fn __gos_term_read_ready(fd: i64) -> Result<Vec<u8>, errors::Error> {
    Err(errors::new("term::read_input: this target has no terminal"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", windows)))]
fn __gos_term_read_byte(fd: i64) -> Result<i64, errors::Error> {
    Err(errors::new("term::read_password: this target has no terminal"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd", windows)))]
fn __gos_term_enter_quiet_on(fd: i64, held: Fn() -> ()) -> Result<__gos_term_RawMode, errors::Error> {
    Err(errors::new("term::read_password: this target has no terminal"))
}
"#;

/// Real-struct + wrapper source for `std::process::run` / `run_in`. The
/// leaf answers `(stdout, stderr, code)` as a counted tuple that owns both
/// strings; the wrapper folds it into the `Output` struct.
const PROCESS_WRAPPERS: &str = r"
struct __gos_process_Output { stdout: String, stderr: String, code: i64 }
fn __gos_process_run(program: String, args: Vec<String>) -> Result<__gos_process_Output, errors::Error> {
    let stdout, stderr, code = __gos_process_run_raw(program, args)?
    Ok(__gos_process_Output { stdout: stdout, stderr: stderr, code: code })
}
fn __gos_process_run_in(program: String, args: Vec<String>, dir: String, env: Vec<(String, String)>) -> Result<__gos_process_Output, errors::Error> {
    let stdout, stderr, code = __gos_process_run_in_raw(program, args, dir, env)?
    Ok(__gos_process_Output { stdout: stdout, stderr: stderr, code: code })
}
fn __gos_process_pipeline_run(commands: Vec<String>) -> Result<__gos_process_Output, errors::Error> {
    let stdout, stderr, code = __gos_process_pipeline_run_raw(commands)?
    Ok(__gos_process_Output { stdout: stdout, stderr: stderr, code: code })
}
";

/// `std::process::Command`, `Stdio`, and `Child`, written in Gossamer over
/// the runtime's `gos_rt_command_*` entries, so every tier runs the same
/// code. `spawn_piped` is a `Command` with piped stdin and stdout.
const PROCESS_COMMAND_WRAPPERS: &str = r#"
enum __gos_process_Stdio {
    Inherit,
    Null,
    Piped,
    File(fs::File),
}

struct __gos_process_Command {
    __program: String,
    __spec: Vec<u8>,
    __stdin: __gos_process_Stdio,
    __stdout: __gos_process_Stdio,
    __stderr: __gos_process_Stdio,
    __flags: i64,
    __ctty: i64,
}

struct __gos_process_Child {
    __handle: i64,
    __pid: i64,
}

fn __gos_process_record(mut spec: Vec<u8>, tag: u8, text: String) -> Vec<u8> {
    let bytes = text.bytes()
    let n = bytes.len()
    spec.push(tag)
    spec.push((n & 255) as u8)
    spec.push((n >> 8 & 255) as u8)
    spec.push((n >> 16 & 255) as u8)
    spec.push((n >> 24 & 255) as u8)
    for byte in bytes {
        spec.push(byte)
    }
    spec
}

fn __gos_process_stdio_mode(stdio: __gos_process_Stdio) -> Result<(i64, i64), errors::Error> {
    match stdio {
        __gos_process_Stdio::Inherit => Ok((0, -1)),
        __gos_process_Stdio::Null => Ok((1, -1)),
        __gos_process_Stdio::Piped => Ok((2, -1)),
        __gos_process_Stdio::File(file) => Ok((3, file.fd()?)),
    }
}

fn __gos_process_command_error(code: i64) -> errors::Error {
    let mut empty = #[0u8; 0]
    let len = unsafe { gos_rt_command_error(code, &mut empty, 0) } as i64
    let mut text = #[0u8; len]
    unsafe { gos_rt_command_error(code, &mut text, len as u64) }
    match String::from_utf8(text) {
        Ok(message) => errors::new(message),
        Err(e) => errors::wrap(e, "process::Command"),
    }
}

impl __gos_process_Command {
    fn new(program: String) -> __gos_process_Command {
        __gos_process_Command {
            __program: program,
            __spec: __gos_process_record(#[], 80u8, program),
            __stdin: __gos_process_Stdio::Inherit,
            __stdout: __gos_process_Stdio::Inherit,
            __stderr: __gos_process_Stdio::Inherit,
            __flags: 0,
            __ctty: -1,
        }
    }

    fn arg(self, arg: String) -> __gos_process_Command {
        let mut next = self
        next.__spec = __gos_process_record(next.__spec, 65u8, arg)
        next
    }

    fn args(self, args: [String]) -> __gos_process_Command {
        let mut next = self
        for arg in args {
            next.__spec = __gos_process_record(next.__spec, 65u8, arg)
        }
        next
    }

    fn env(self, key: String, value: String) -> __gos_process_Command {
        let mut next = self
        next.__spec = __gos_process_record(next.__spec, 69u8, f"{key}={value}")
        next
    }

    fn env_remove(self, key: String) -> __gos_process_Command {
        let mut next = self
        next.__spec = __gos_process_record(next.__spec, 82u8, key)
        next
    }

    fn env_clear(self) -> __gos_process_Command {
        let mut next = self
        next.__spec = __gos_process_record(next.__spec, 67u8, "")
        next
    }

    fn dir(self, dir: String) -> __gos_process_Command {
        let mut next = self
        next.__spec = __gos_process_record(next.__spec, 68u8, dir)
        next
    }

    fn stdin(self, stdio: __gos_process_Stdio) -> __gos_process_Command {
        let mut next = self
        next.__stdin = stdio
        next
    }

    fn stdout(self, stdio: __gos_process_Stdio) -> __gos_process_Command {
        let mut next = self
        next.__stdout = stdio
        next
    }

    fn stderr(self, stdio: __gos_process_Stdio) -> __gos_process_Command {
        let mut next = self
        next.__stderr = stdio
        next
    }

    fn new_process_group(self) -> __gos_process_Command {
        let mut next = self
        next.__flags = next.__flags | 1
        next
    }

    fn new_session(self) -> __gos_process_Command {
        let mut next = self
        next.__flags = next.__flags | 2
        next
    }

    fn controlling_terminal(self, fd: i64) -> __gos_process_Command {
        let mut next = self
        next.__ctty = fd
        next
    }

    fn spawn(&self) -> Result<__gos_process_Child, errors::Error> {
        let in_mode, in_fd = __gos_process_stdio_mode(self.__stdin)?
        let out_mode, out_fd = __gos_process_stdio_mode(self.__stdout)?
        let err_mode, err_fd = __gos_process_stdio_mode(self.__stderr)?
        let stdio = #[in_mode, out_mode, err_mode, in_fd, out_fd, err_fd]
        let spec = self.__spec
        let handle = unsafe {
            gos_rt_command_spawn(spec, spec.len() as u64, stdio, self.__flags, self.__ctty)
        }
        if handle < 0 {
            return Err(__gos_process_command_error(handle))
        }
        let pid = unsafe { gos_rt_command_pid(handle) }
        Ok(__gos_process_Child { __handle: handle, __pid: pid })
    }

    fn status(&self) -> Result<i64, errors::Error> {
        self.spawn()?.wait()
    }

    fn output(&self) -> Result<__gos_process_Output, errors::Error> {
        let mut piped = self.stdout(__gos_process_Stdio::Piped).stderr(__gos_process_Stdio::Piped)
        let inherits_stdin = match piped.__stdin {
            __gos_process_Stdio::Inherit => true,
            _ => false,
        }
        if inherits_stdin {
            piped = piped.stdin(__gos_process_Stdio::Null)
        }
        let child = piped.spawn()?
        let mut code = 0
        let done = unsafe { gos_rt_command_collect(child.__handle, &mut code) }
        if done < 0 {
            return Err(__gos_process_command_error(done))
        }
        let stdout = child.__take_text(1)?
        let stderr = child.__take_text(2)?
        Ok(__gos_process_Output { stdout: stdout, stderr: stderr, code: code })
    }
}

impl __gos_process_Child {
    fn id(&self) -> i64 {
        self.__pid
    }

    fn __read(&self, stream: i64, mode: i64, max: i64) -> Result<Option<Vec<u8>>, errors::Error> {
        let len = unsafe { gos_rt_command_read(self.__handle, stream, mode, max) }
        if len == -1 {
            return Ok(None)
        }
        if len < 0 {
            return Err(__gos_process_command_error(len))
        }
        let mut bytes = #[0u8; len]
        unsafe { gos_rt_command_take(self.__handle, stream, &mut bytes, len as u64) }
        Ok(Some(bytes))
    }

    fn __take_text(&self, stream: i64) -> Result<String, errors::Error> {
        let len = unsafe { gos_rt_command_pending(self.__handle, stream) } as i64
        let mut bytes = #[0u8; len]
        unsafe { gos_rt_command_take(self.__handle, stream, &mut bytes, len as u64) }
        String::from_utf8(bytes).map_err(|e| errors::wrap(e, "process::Child"))
    }

    fn __text(&self, stream: i64, mode: i64) -> Result<Option<String>, errors::Error> {
        match self.__read(stream, mode, 0)? {
            Some(bytes) => Ok(Some(String::from_utf8(bytes).map_err(|e| errors::wrap(e, "process::Child"))?)),
            None => Ok(None),
        }
    }

    fn write_stdin(&self, text: String) -> bool {
        self.write_stdin_bytes(text.bytes()).is_ok()
    }

    fn write_stdin_bytes(&self, data: [u8]) -> Result<(), errors::Error> {
        let done = unsafe { gos_rt_command_write(self.__handle, data, data.len() as u64) }
        if done < 0 {
            return Err(__gos_process_command_error(done))
        }
        Ok(())
    }

    fn close_stdin(&self) {
        unsafe { gos_rt_command_close(self.__handle, 0) }
    }

    fn read_line(&self) -> Option<String> {
        self.__text(1, 1).unwrap_or(None)
    }

    fn read_stdout(&self) -> String {
        self.__text(1, 2).unwrap_or(None).unwrap_or("")
    }

    fn read_stderr(&self) -> String {
        self.__text(2, 2).unwrap_or(None).unwrap_or("")
    }

    fn read_stdout_line(&self) -> Result<Option<String>, errors::Error> {
        self.__text(1, 1)
    }

    fn read_stderr_line(&self) -> Result<Option<String>, errors::Error> {
        self.__text(2, 1)
    }

    fn read_stdout_chunk(&self, max: i64) -> Result<Option<Vec<u8>>, errors::Error> {
        self.__read(1, 0, max)
    }

    fn read_stderr_chunk(&self, max: i64) -> Result<Option<Vec<u8>>, errors::Error> {
        self.__read(2, 0, max)
    }

    fn wait(&self) -> Result<i64, errors::Error> {
        let mut code = 0
        let done = unsafe { gos_rt_command_wait(self.__handle, -1, &mut code) }
        if done < 0 {
            return Err(__gos_process_command_error(done))
        }
        Ok(code)
    }

    fn wait_timeout(&self, ms: i64) -> Result<Option<i64>, errors::Error> {
        let mut code = 0
        let done = unsafe { gos_rt_command_wait(self.__handle, ms, &mut code) }
        if done < 0 {
            return Err(__gos_process_command_error(done))
        }
        if done == 0 {
            return Ok(None)
        }
        Ok(Some(code))
    }

    fn kill(&self) -> bool {
        unsafe { gos_rt_command_kill(self.__handle, 9, 0) } == 0
    }

    fn signal(&self, signal: i64) -> Result<(), errors::Error> {
        let done = unsafe { gos_rt_command_kill(self.__handle, signal, 0) }
        if done < 0 {
            return Err(__gos_process_command_error(done))
        }
        Ok(())
    }

    fn kill_group(&self, signal: i64 = 15) -> Result<(), errors::Error> {
        let done = unsafe { gos_rt_command_kill(self.__handle, signal, 1) }
        if done < 0 {
            return Err(__gos_process_command_error(done))
        }
        Ok(())
    }
}

fn __gos_process_spawn_piped(program: String, args: Vec<String>) -> Result<__gos_process_Child, errors::Error> {
    __gos_process_Command::new(program)
        .args(args)
        .stdin(__gos_process_Stdio::Piped)
        .stdout(__gos_process_Stdio::Piped)
        .stderr(__gos_process_Stdio::Null)
        .spawn()
}

#[cfg(not(target_family = "wasm"))]
unsafe extern "C" {
    fn gos_rt_command_spawn(spec: [u8], len: u64, stdio: [i64], flags: i64, ctty: i64) -> i64
    fn gos_rt_command_error(code: i64, dst: &mut [u8], cap: u64) -> u64
    fn gos_rt_command_pid(handle: i64) -> i64
    fn gos_rt_command_write(handle: i64, src: [u8], len: u64) -> i64
    fn gos_rt_command_close(handle: i64, stream: i64)
    fn gos_rt_command_read(handle: i64, stream: i64, mode: i64, max: i64) -> i64
    fn gos_rt_command_take(handle: i64, stream: i64, dst: &mut [u8], cap: u64) -> u64
    fn gos_rt_command_pending(handle: i64, stream: i64) -> u64
    fn gos_rt_command_wait(handle: i64, timeout_ms: i64, code: &mut i64) -> i64
    fn gos_rt_command_kill(handle: i64, signal: i64, group: i64) -> i64
    fn gos_rt_command_collect(handle: i64, code: &mut i64) -> i64
}
"#;

/// Spellings that reach [`PROCESS_COMMAND_WRAPPERS`].
const PROCESS_COMMAND_MARKERS: &[&str] = &[
    "process::Command",
    "process::Stdio",
    "process::Child",
    "process::spawn_piped",
];

/// Spellings that reach the `process` wrappers.
const PROCESS_MARKERS: &[&str] = &["process::run", "process::pipeline_run", "process::Output"];

/// `http::Http2Config` as a real Gossamer struct, so the tuning fields
/// read the same words on every tier instead of leaving the compiled
/// tiers with an opaque type they cannot construct. The defaults must
/// match `gossamer_std::http_h2::Config::default()`, which
/// `http2_config_defaults_match_the_runtime` pins.
const HTTP2_CONFIG_WRAPPERS: &str = r"
struct __gos_http_Http2Config { max_concurrent_streams: i64, initial_window_size: i64, initial_connection_window_size: i64, max_frame_size: i64, max_header_list_size: i64 }
fn __gos_http_Http2Config_default() -> __gos_http_Http2Config {
    __gos_http_Http2Config { max_concurrent_streams: 100, initial_window_size: 1048576, initial_connection_window_size: 8388608, max_frame_size: 16384, max_header_list_size: 16384 }
}
";

/// `http::Panic` and `server.on_panic(f)`: the runtime hands the hook the
/// request with the panic's message and call stack as two strings, and the
/// wrapper builds the value `f` reads.
const HTTP_PANIC_WRAPPERS: &str = r"
struct __gos_http_Panic { message: String, backtrace: String }
fn __gos_http_server_on_panic(server: http::Server, f: Fn(http::Request, __gos_http_Panic) -> http::Response) -> http::Server {
    __gos_http_server_on_panic_raw(server, |r: http::Request, message: String, backtrace: String| f(r, __gos_http_Panic { message, backtrace }))
    server
}
";

/// The guard a `let`-bound `m.lock()` answers: the mutex and the
/// acquisition it holds. The binding's scope releases it at every exit, and
/// `unlock` releases it sooner; a release of a hold already given up does
/// nothing.
const MUTEX_GUARD_WRAPPERS: &str = r"
struct __gos_sync_MutexGuard { mutex: sync::Mutex, generation: i64 }
impl __gos_sync_MutexGuard {
    fn unlock(&self) { self.mutex.__release(self.generation) }
}
fn __gos_sync_mutex_guard(mutex: sync::Mutex) -> __gos_sync_MutexGuard {
    let generation = mutex.__acquire()
    __gos_sync_MutexGuard { mutex: mutex, generation: generation }
}
";

/// Immutable UTF-8 path value implemented in ordinary Gossamer so its
/// representation and behavior are identical in VM, JIT, and AOT execution.
const PATH_WRAPPERS: &str = r"
struct __gos_path_Path { value: String }
impl __gos_path_Path {
    fn new(value: String) -> __gos_path_Path { __gos_path_Path { value: value } }
    fn as_str(&self) -> String { self.value }
    fn join(&self, segment: String) -> __gos_path_Path { __gos_path_Path { value: path::join(self.value, segment) } }
    fn parent(&self) -> Option<__gos_path_Path> {
        match path::parent(self.value) { Some(value) => Some(__gos_path_Path { value: value }), None => None }
    }
    fn file_name(&self) -> Option<String> { path::file_name(self.value) }
    fn stem(&self) -> Option<String> { path::file_stem(self.value) }
    fn extension(&self) -> Option<String> { path::extension(self.value) }
    fn normalize(&self) -> __gos_path_Path { __gos_path_Path { value: path::normalize(self.value) } }
    fn is_absolute(&self) -> bool { path::is_absolute(self.value) }
    fn starts_with(&self, prefix: __gos_path_Path) -> bool { path::starts_with(self.value, prefix.value) }
}
";

/// Real-struct + wrapper source for `std::archive::tar` (read).
/// `write` lowers directly (no struct).
const TAR_WRAPPERS: &str = r#"
struct __gos_tar_TarEntry { name: String, data: Vec<u8>, is_dir: bool }
fn __gos_tar_entries(raws: Vec<(String, Vec<u8>, bool)>) -> Vec<__gos_tar_TarEntry> {
    let mut out: Vec<__gos_tar_TarEntry> = Vec::from([])
    for r in raws {
        out.push(__gos_tar_TarEntry { name: r.0, data: r.1, is_dir: r.2 })
    }
    out
}
fn __gos_tar_read(data: Vec<u8>) -> Result<Vec<__gos_tar_TarEntry>, errors::Error> {
    Ok(__gos_tar_entries(__gos_tar_read_raw(data, -1, -1, -1)?))
}
fn __gos_tar_read_limited(data: Vec<u8>, max_entries: i64, max_entry_bytes: i64, max_total_bytes: i64) -> Result<Vec<__gos_tar_TarEntry>, errors::Error> {
    if max_entries < 0 || max_entry_bytes < 0 || max_total_bytes < 0 {
        return Err(errors::new("tar::read_limited: limits must not be negative"))
    }
    Ok(__gos_tar_entries(__gos_tar_read_raw(data, max_entries, max_entry_bytes, max_total_bytes)?))
}
"#;

/// Real-struct + wrapper source for `std::archive::zip` (read).
const ZIP_WRAPPERS: &str = r#"
struct __gos_zip_ZipEntry { name: String, data: Vec<u8>, is_dir: bool }
fn __gos_zip_entries(raws: Vec<(String, Vec<u8>, bool)>) -> Vec<__gos_zip_ZipEntry> {
    let mut out: Vec<__gos_zip_ZipEntry> = Vec::from([])
    for r in raws {
        out.push(__gos_zip_ZipEntry { name: r.0, data: r.1, is_dir: r.2 })
    }
    out
}
fn __gos_zip_read(data: Vec<u8>) -> Result<Vec<__gos_zip_ZipEntry>, errors::Error> {
    Ok(__gos_zip_entries(__gos_zip_read_raw(data, -1, -1, -1)?))
}
fn __gos_zip_read_limited(data: Vec<u8>, max_entries: i64, max_entry_bytes: i64, max_total_bytes: i64) -> Result<Vec<__gos_zip_ZipEntry>, errors::Error> {
    if max_entries < 0 || max_entry_bytes < 0 || max_total_bytes < 0 {
        return Err(errors::new("zip::read_limited: limits must not be negative"))
    }
    Ok(__gos_zip_entries(__gos_zip_read_raw(data, max_entries, max_entry_bytes, max_total_bytes)?))
}
"#;

/// Real-struct + wrapper source for `std::database::sql`. `Conn` /
/// `Rows` / `Row` / `Tx` are real Gossamer structs holding an opaque
/// `i64` handle; methods call scalar-shaped `__gos_sql_*_raw` leaf
/// intrinsics (sentinel error convention, message via
/// `__gos_sql_last_error_raw`), so the same code runs on every tier.
const SQL_WRAPPERS: &str = r#"
enum __gos_sql_Value { Null, Bool(bool), Int(i64), Float(f64), Text(String), Blob(Vec<u8>) }
enum __gos_sql_IsolationLevel { Default, ReadUncommitted, ReadCommitted, RepeatableRead, Serializable }
struct __gos_sql_Conn { __handle: i64 }
impl Drop for __gos_sql_Conn {
    fn drop(&mut self) {
        let _ = __gos_sql_conn_close_raw(self.__handle)
    }
}
struct __gos_sql_Rows { __handle: i64, __conn: Option<__gos_sql_Conn> = None }
struct __gos_sql_Row { __handle: i64 }
struct __gos_sql_Tx { __handle: i64, __conn: Option<__gos_sql_Conn> = None }
struct __gos_sql_Stmt { __handle: i64, __conn: Option<__gos_sql_Conn> = None }
struct __gos_sql_Pool { __handle: i64 }
struct __gos_sql_Notification { channel: String, payload: String, process_id: i64 }
struct __gos_sql_Select { table: String, cols: Vec<String>, wheres: Vec<String>, binds: Vec<__gos_sql_Value>, order: String, lim: i64, off: i64 }
fn __gos_sql_err() -> errors::Error {
    errors::new(__gos_sql_last_error_raw())
}
fn __gos_sql_row_guard(k: i64) -> Result<(), errors::Error> {
    if k == -2 { return Err(errors::new("sql: row is no longer valid (cursor advanced or rows closed)")) }
    Ok(())
}
fn __gos_sql_open(name: String, url: String) -> Result<__gos_sql_Conn, errors::Error> {
    let h = __gos_sql_open_raw(name, url)
    if h < 0 { return Err(__gos_sql_err()) }
    Ok(__gos_sql_Conn { __handle: h })
}
fn __gos_sql_drivers() -> Vec<String> {
    let joined = __gos_sql_drivers_raw()
    if joined == "" { return Vec::from([]) }
    joined.split(",")
}
fn __gos_sql_bind(params: [__gos_sql_Value]) -> i64 {
    let p = __gos_sql_params_new_raw()
    for v in params {
        match v {
            __gos_sql_Value::Null => __gos_sql_params_push_null_raw(p),
            __gos_sql_Value::Bool(b) => __gos_sql_params_push_bool_raw(p, if b { 1 } else { 0 }),
            __gos_sql_Value::Int(n) => __gos_sql_params_push_int_raw(p, n),
            __gos_sql_Value::Float(f) => __gos_sql_params_push_float_raw(p, f),
            __gos_sql_Value::Text(s) => __gos_sql_params_push_text_raw(p, s),
            __gos_sql_Value::Blob(b) => __gos_sql_params_push_blob_raw(p, b),
        }
    }
    p
}
impl __gos_sql_Conn {
    fn execute(&mut self, sql: String, params: [__gos_sql_Value]) -> Result<i64, errors::Error> {
        let n = __gos_sql_conn_execute_raw(self.__handle, sql, __gos_sql_bind(params))
        if n < 0 { return Err(__gos_sql_err()) }
        Ok(n)
    }
    fn query(&mut self, sql: String, params: [__gos_sql_Value]) -> Result<__gos_sql_Rows, errors::Error> {
        let h = __gos_sql_conn_query_raw(self.__handle, sql, __gos_sql_bind(params))
        if h < 0 { return Err(__gos_sql_err()) }
        Ok(__gos_sql_Rows { __handle: h, __conn: Some(*self) })
    }
    fn query_each(&mut self, sql: String, params: [__gos_sql_Value], f: Fn(__gos_sql_Row)) -> Result<(), errors::Error> {
        let h = __gos_sql_conn_query_raw(self.__handle, sql, __gos_sql_bind(params))
        if h < 0 { return Err(__gos_sql_err()) }
        let mut rows = __gos_sql_Rows { __handle: h }
        defer rows.close()
        loop {
            let next = rows.next_row()?
            let Some(row) = next else { break }
            f(row)
        }
        Ok(())
    }
    fn begin(&mut self) -> Result<__gos_sql_Tx, errors::Error> {
        let h = __gos_sql_conn_begin_raw(self.__handle)
        if h < 0 { return Err(__gos_sql_err()) }
        Ok(__gos_sql_Tx { __handle: h, __conn: Some(*self) })
    }
    fn begin_with(&mut self, iso: __gos_sql_IsolationLevel) -> Result<__gos_sql_Tx, errors::Error> {
        let code = match iso {
            __gos_sql_IsolationLevel::Default => 0,
            __gos_sql_IsolationLevel::ReadUncommitted => 1,
            __gos_sql_IsolationLevel::ReadCommitted => 2,
            __gos_sql_IsolationLevel::RepeatableRead => 3,
            __gos_sql_IsolationLevel::Serializable => 4,
        }
        let h = __gos_sql_conn_begin_with_raw(self.__handle, code)
        if h < 0 { return Err(__gos_sql_err()) }
        Ok(__gos_sql_Tx { __handle: h, __conn: Some(*self) })
    }
    fn ping(&mut self) -> Result<(), errors::Error> {
        if __gos_sql_conn_ping_raw(self.__handle) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
    fn set_busy_timeout(&mut self, ms: i64) -> Result<(), errors::Error> {
        if __gos_sql_conn_set_busy_timeout_raw(self.__handle, ms) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
    fn interrupt(&self) {
        let _ = __gos_sql_conn_interrupt_raw(self.__handle)
    }
    fn prepare(&mut self, sql: String) -> Result<__gos_sql_Stmt, errors::Error> {
        let h = __gos_sql_conn_prepare_raw(self.__handle, sql)
        if h < 0 { return Err(__gos_sql_err()) }
        Ok(__gos_sql_Stmt { __handle: h, __conn: Some(*self) })
    }
    fn copy_in(&mut self, sql: String, data: [u8]) -> Result<i64, errors::Error> {
        let n = __gos_sql_conn_copy_in_raw(self.__handle, sql, data)
        if n < 0 { return Err(__gos_sql_err()) }
        Ok(n)
    }
    fn copy_out(&mut self, sql: String) -> Result<Vec<u8>, errors::Error> {
        if __gos_sql_conn_copy_out_run_raw(self.__handle, sql) < 0 { return Err(__gos_sql_err()) }
        Ok(__gos_sql_conn_copy_out_take_raw(self.__handle))
    }
    fn listen(&mut self, channel: String) -> Result<(), errors::Error> {
        if __gos_sql_conn_listen_raw(self.__handle, channel) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
    fn unlisten(&mut self, channel: String) -> Result<(), errors::Error> {
        if __gos_sql_conn_unlisten_raw(self.__handle, channel) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
    fn poll_notification(&mut self, timeout_ms: i64) -> Result<Option<__gos_sql_Notification>, errors::Error> {
        let s = __gos_sql_conn_poll_notification_raw(self.__handle, timeout_ms)
        if s < 0 { return Err(__gos_sql_err()) }
        if s == 0 { return Ok(None) }
        Ok(Some(__gos_sql_Notification {
            channel: __gos_sql_notification_channel_raw(self.__handle),
            payload: __gos_sql_notification_payload_raw(self.__handle),
            process_id: __gos_sql_notification_pid_raw(self.__handle),
        }))
    }
    fn last_insert_id(&self) -> Option<i64> {
        if __gos_sql_conn_has_last_insert_id_raw(self.__handle) == 0 { return None }
        Some(__gos_sql_conn_last_insert_id_raw(self.__handle))
    }
    fn close(&mut self) -> Result<(), errors::Error> {
        if __gos_sql_conn_close_raw(self.__handle) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
}
impl __gos_sql_Stmt {
    fn execute(&mut self, params: [__gos_sql_Value]) -> Result<i64, errors::Error> {
        let n = __gos_sql_stmt_execute_raw(self.__handle, __gos_sql_bind(params))
        if n < 0 { return Err(__gos_sql_err()) }
        Ok(n)
    }
    fn query(&mut self, params: [__gos_sql_Value]) -> Result<__gos_sql_Rows, errors::Error> {
        let h = __gos_sql_stmt_query_raw(self.__handle, __gos_sql_bind(params))
        if h < 0 { return Err(__gos_sql_err()) }
        Ok(__gos_sql_Rows { __handle: h, __conn: self.__conn })
    }
    fn close(&mut self) {
        let _ = __gos_sql_stmt_close_raw(self.__handle)
    }
}
impl __gos_sql_Pool {
    fn acquire(&self) -> Result<__gos_sql_Conn, errors::Error> {
        let h = __gos_sql_pool_get_raw(self.__handle)
        if h < 0 { return Err(__gos_sql_err()) }
        Ok(__gos_sql_Conn { __handle: h })
    }
    fn live(&self) -> i64 {
        __gos_sql_pool_live_raw(self.__handle)
    }
    fn idle(&self) -> i64 {
        __gos_sql_pool_idle_raw(self.__handle)
    }
    fn close_idle(&self) {
        let _ = __gos_sql_pool_close_idle_raw(self.__handle)
    }
}
fn __gos_sql_pool_open(driver: String, url: String, max: i64) -> Result<__gos_sql_Pool, errors::Error> {
    __gos_sql_pool_open_with(driver, url, 0, max, 30000, 300000, 1800000)
}
fn __gos_sql_pool_open_with(driver: String, url: String, min: i64, max: i64, acquire_ms: i64, idle_ms: i64, lifetime_ms: i64) -> Result<__gos_sql_Pool, errors::Error> {
    let h = __gos_sql_pool_new_raw(driver, url, min, max, acquire_ms, idle_ms, lifetime_ms)
    if h < 0 { return Err(__gos_sql_err()) }
    Ok(__gos_sql_Pool { __handle: h })
}
fn __gos_sql_migrate_up(db: &mut __gos_sql_Conn, dir: String) -> Result<i64, errors::Error> {
    let n = __gos_sql_migrate_up_raw(db.__handle, dir)
    if n < 0 { return Err(__gos_sql_err()) }
    Ok(n)
}
fn __gos_sql_join(parts: [String], sep: String) -> String {
    let mut out = ""
    let mut first = true
    for p in parts {
        if first {
            out = format("{}", p)
            first = false
        } else {
            out = format("{}{}{}", out, sep, p)
        }
    }
    out
}
fn __gos_sql_select_new(table: String) -> __gos_sql_Select {
    __gos_sql_Select { table: table.clone(), cols: Vec::from([]), wheres: Vec::from([]), binds: Vec::from([]), order: "", lim: -1, off: -1 }
}
fn __gos_sql_copy_strs(xs: [String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::from([])
    for x in xs { out.push(x) }
    out
}
fn __gos_sql_copy_vals(xs: [__gos_sql_Value]) -> Vec<__gos_sql_Value> {
    let mut out: Vec<__gos_sql_Value> = Vec::from([])
    for x in xs { out.push(x) }
    out
}
fn __gos_sql_is_simple_ident(s: String) -> bool {
    let n = s.byte_len()
    if n == 0 { return false }
    let mut i = 0
    let mut dots = 0
    let mut start = true
    while i < n {
        let b = s.byte_at(i)
        if b == 46 {
            if start { return false }
            dots += 1
            if dots > 1 { return false }
            start = true
            i += 1
            continue
        }
        let alpha = (b >= 65 && b <= 90) || (b >= 97 && b <= 122) || b == 95
        if start {
            if !alpha { return false }
            start = false
        } else {
            if !(alpha || (b >= 48 && b <= 57)) { return false }
        }
        i += 1
    }
    if start { return false }
    true
}
fn __gos_sql_quote_ident(ident: String) -> String {
    if __gos_sql_is_simple_ident(ident) {
        return format("{}", ident)
    }
    format("\"{}\"", ident.replace("\"", "\"\""))
}
fn __gos_sql_quote_idents(xs: [String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::from([])
    for x in xs { out.push(__gos_sql_quote_ident(x)) }
    out
}
impl __gos_sql_Select {
    fn columns(&self, cols: [String]) -> __gos_sql_Select {
        let mut c = __gos_sql_copy_strs(self.cols)
        for x in cols { c.push(x) }
        __gos_sql_Select { table: self.table, cols: c, wheres: __gos_sql_copy_strs(self.wheres), binds: __gos_sql_copy_vals(self.binds), order: self.order, lim: self.lim, off: self.off }
    }
    fn where_eq(&self, column: String, v: __gos_sql_Value) -> __gos_sql_Select {
        let mut b = __gos_sql_copy_vals(self.binds)
        b.push(v)
        let mut w = __gos_sql_copy_strs(self.wheres)
        w.push(format("{} = ${}", __gos_sql_quote_ident(column), b.len()))
        __gos_sql_Select { table: self.table, cols: __gos_sql_copy_strs(self.cols), wheres: w, binds: b, order: self.order, lim: self.lim, off: self.off }
    }
    fn order_by(&self, column: String, ascending: bool) -> __gos_sql_Select {
        let dir = if ascending { "ASC" } else { "DESC" }
        __gos_sql_Select { table: self.table, cols: __gos_sql_copy_strs(self.cols), wheres: __gos_sql_copy_strs(self.wheres), binds: __gos_sql_copy_vals(self.binds), order: format("{} {}", __gos_sql_quote_ident(column), dir), lim: self.lim, off: self.off }
    }
    fn limit(&self, n: i64) -> __gos_sql_Select {
        __gos_sql_Select { table: self.table, cols: __gos_sql_copy_strs(self.cols), wheres: __gos_sql_copy_strs(self.wheres), binds: __gos_sql_copy_vals(self.binds), order: self.order, lim: n, off: self.off }
    }
    fn offset(&self, n: i64) -> __gos_sql_Select {
        __gos_sql_Select { table: self.table, cols: __gos_sql_copy_strs(self.cols), wheres: __gos_sql_copy_strs(self.wheres), binds: __gos_sql_copy_vals(self.binds), order: self.order, lim: self.lim, off: n }
    }
    fn params(&self) -> Vec<__gos_sql_Value> {
        __gos_sql_copy_vals(self.binds)
    }
    fn render(&self) -> String {
        let cols = if self.cols.len() == 0 { "*" } else { __gos_sql_join(__gos_sql_quote_idents(self.cols), ", ") }
        let mut out = format("SELECT {} FROM {}", cols, __gos_sql_quote_ident(self.table))
        if self.wheres.len() > 0 {
            out = format("{} WHERE {}", out, __gos_sql_join(self.wheres, " AND "))
        }
        if self.order != "" {
            out = format("{} ORDER BY {}", out, self.order)
        }
        if self.lim >= 0 {
            out = format("{} LIMIT {}", out, self.lim)
        }
        if self.off >= 0 {
            out = format("{} OFFSET {}", out, self.off)
        }
        out
    }
}
impl __gos_sql_Rows {
    fn next_row(&mut self) -> Result<Option<__gos_sql_Row>, errors::Error> {
        let h = __gos_sql_rows_next_row_raw(self.__handle)
        if h < 0 { return Err(__gos_sql_err()) }
        if h == 0 { return Ok(None) }
        Ok(Some(__gos_sql_Row { __handle: h }))
    }
    fn close(&mut self) -> Result<(), errors::Error> {
        if __gos_sql_rows_close_raw(self.__handle) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
    fn columns(&self) -> Vec<String> {
        let joined = __gos_sql_rows_columns_raw(self.__handle)
        if joined == "" { return Vec::from([]) }
        joined.split(",")
    }
}
impl __gos_sql_Row {
    fn get_i64(&self, column: String) -> Result<i64, errors::Error> {
        let k = __gos_sql_row_kind_raw(self.__handle, column)
        __gos_sql_row_guard(k)?
        if k != 2 {
            return Err(errors::newf("sql: column {} is not Int", column))
        }
        Ok(__gos_sql_row_get_i64_raw(self.__handle, column))
    }
    fn get_f64(&self, column: String) -> Result<f64, errors::Error> {
        let k = __gos_sql_row_kind_raw(self.__handle, column)
        __gos_sql_row_guard(k)?
        if k != 3 && k != 2 {
            return Err(errors::newf("sql: column {} is not Float", column))
        }
        Ok(__gos_sql_row_get_f64_raw(self.__handle, column))
    }
    fn get_bool(&self, column: String) -> Result<bool, errors::Error> {
        let k = __gos_sql_row_kind_raw(self.__handle, column)
        __gos_sql_row_guard(k)?
        if k != 1 {
            return Err(errors::newf("sql: column {} is not Bool", column))
        }
        Ok(__gos_sql_row_get_bool_raw(self.__handle, column) != 0)
    }
    fn get_text(&self, column: String) -> Result<String, errors::Error> {
        let k = __gos_sql_row_kind_raw(self.__handle, column)
        __gos_sql_row_guard(k)?
        if k != 4 {
            return Err(errors::newf("sql: column {} is not Text", column))
        }
        Ok(__gos_sql_row_get_text_raw(self.__handle, column))
    }
    fn get_blob(&self, column: String) -> Result<Vec<u8>, errors::Error> {
        let k = __gos_sql_row_kind_raw(self.__handle, column)
        __gos_sql_row_guard(k)?
        if k != 5 {
            return Err(errors::newf("sql: column {} is not Blob", column))
        }
        Ok(__gos_sql_row_get_blob_raw(self.__handle, column))
    }
    fn get_opt_i64(&self, column: String) -> Result<Option<i64>, errors::Error> {
        let k = __gos_sql_row_kind_raw(self.__handle, column)
        __gos_sql_row_guard(k)?
        if k == 0 { return Ok(None) }
        if k != 2 { return Err(errors::newf("sql: column {} is not Int", column)) }
        Ok(Some(__gos_sql_row_get_i64_raw(self.__handle, column)))
    }
    fn get_opt_f64(&self, column: String) -> Result<Option<f64>, errors::Error> {
        let k = __gos_sql_row_kind_raw(self.__handle, column)
        __gos_sql_row_guard(k)?
        if k == 0 { return Ok(None) }
        if k != 3 && k != 2 { return Err(errors::newf("sql: column {} is not Float", column)) }
        Ok(Some(__gos_sql_row_get_f64_raw(self.__handle, column)))
    }
    fn get_opt_bool(&self, column: String) -> Result<Option<bool>, errors::Error> {
        let k = __gos_sql_row_kind_raw(self.__handle, column)
        __gos_sql_row_guard(k)?
        if k == 0 { return Ok(None) }
        if k != 1 { return Err(errors::newf("sql: column {} is not Bool", column)) }
        Ok(Some(__gos_sql_row_get_bool_raw(self.__handle, column) != 0))
    }
    fn get_opt_text(&self, column: String) -> Result<Option<String>, errors::Error> {
        let k = __gos_sql_row_kind_raw(self.__handle, column)
        __gos_sql_row_guard(k)?
        if k == 0 { return Ok(None) }
        if k != 4 { return Err(errors::newf("sql: column {} is not Text", column)) }
        Ok(Some(__gos_sql_row_get_text_raw(self.__handle, column)))
    }
    fn is_null(&self, column: String) -> bool {
        __gos_sql_row_kind_raw(self.__handle, column) == 0
    }
    fn width(&self) -> i64 {
        __gos_sql_row_width_raw(self.__handle)
    }
}
impl __gos_sql_Tx {
    fn commit(&mut self) -> Result<(), errors::Error> {
        if __gos_sql_tx_commit_raw(self.__handle) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), errors::Error> {
        if __gos_sql_tx_rollback_raw(self.__handle) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
    fn execute(&mut self, sql: String) -> Result<i64, errors::Error> {
        let n = __gos_sql_tx_execute_raw(self.__handle, sql)
        if n < 0 { return Err(__gos_sql_err()) }
        Ok(n)
    }
    fn execute_params(&mut self, sql: String, params: [__gos_sql_Value]) -> Result<i64, errors::Error> {
        let n = __gos_sql_tx_execute_params_raw(self.__handle, sql, __gos_sql_bind(params))
        if n < 0 { return Err(__gos_sql_err()) }
        Ok(n)
    }
    fn query(&mut self, sql: String, params: [__gos_sql_Value]) -> Result<__gos_sql_Rows, errors::Error> {
        let h = __gos_sql_tx_query_params_raw(self.__handle, sql, __gos_sql_bind(params))
        if h < 0 { return Err(__gos_sql_err()) }
        Ok(__gos_sql_Rows { __handle: h, __conn: self.__conn })
    }
    fn savepoint(&mut self, name: String) -> Result<(), errors::Error> {
        if __gos_sql_tx_savepoint_raw(self.__handle, name) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
    fn release_savepoint(&mut self, name: String) -> Result<(), errors::Error> {
        if __gos_sql_tx_release_savepoint_raw(self.__handle, name) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
    fn last_insert_id(&self) -> Option<i64> {
        if __gos_sql_tx_has_last_insert_id_raw(self.__handle) == 0 { return None }
        Some(__gos_sql_tx_last_insert_id_raw(self.__handle))
    }
    fn rollback_to_savepoint(&mut self, name: String) -> Result<(), errors::Error> {
        if __gos_sql_tx_rollback_to_savepoint_raw(self.__handle, name) < 0 { return Err(__gos_sql_err()) }
        Ok(())
    }
}
struct __gos_sql_ExecResult { rows_affected: i64, last_insert_id: Option<i64> = None }
fn __gos_sql_unsupported(what: String) -> errors::Error {
    errors::new(f"{what} is not supported by this driver")
}
trait __gos_sql_Driver {
    type Conn
    type Stmt
    type Rows
    fn open(&self, url: String) -> Result<Self::Conn, errors::Error>
    fn close(&self, conn: Self::Conn) -> Result<(), errors::Error> { Ok(()) }
    fn prepare(&self, conn: &mut Self::Conn, sql: String) -> Result<Self::Stmt, errors::Error>
    fn execute(&self, stmt: &mut Self::Stmt, params: Vec<__gos_sql_Value>) -> Result<__gos_sql_ExecResult, errors::Error>
    fn query(&self, stmt: &mut Self::Stmt, params: Vec<__gos_sql_Value>) -> Result<Self::Rows, errors::Error>
    fn close_stmt(&self, stmt: Self::Stmt) {}
    fn columns(&self, rows: Self::Rows) -> Vec<String>
    fn next_row(&self, rows: &mut Self::Rows) -> Result<Option<Vec<__gos_sql_Value>>, errors::Error>
    fn close_rows(&self, rows: Self::Rows) {}
    fn begin(&self, conn: &mut Self::Conn, iso: __gos_sql_IsolationLevel) -> Result<(), errors::Error> { Err(__gos_sql_unsupported("begin")) }
    fn commit(&self, conn: &mut Self::Conn) -> Result<(), errors::Error> { Err(__gos_sql_unsupported("commit")) }
    fn rollback(&self, conn: &mut Self::Conn) -> Result<(), errors::Error> { Err(__gos_sql_unsupported("rollback")) }
    fn ping(&self, conn: &mut Self::Conn) -> Result<(), errors::Error> { Ok(()) }
    fn set_busy_timeout(&self, conn: &mut Self::Conn, ms: i64) -> Result<(), errors::Error> { Err(__gos_sql_unsupported("set_busy_timeout")) }
    fn copy_in(&self, conn: &mut Self::Conn, sql: String, data: Vec<u8>) -> Result<i64, errors::Error> { Err(__gos_sql_unsupported("copy_in")) }
    fn copy_out(&self, conn: &mut Self::Conn, sql: String) -> Result<Vec<u8>, errors::Error> { Err(__gos_sql_unsupported("copy_out")) }
    fn listen(&self, conn: &mut Self::Conn, channel: String) -> Result<(), errors::Error> { Err(__gos_sql_unsupported("listen")) }
    fn unlisten(&self, conn: &mut Self::Conn, channel: String) -> Result<(), errors::Error> { Err(__gos_sql_unsupported("unlisten")) }
    fn poll_notification(&self, conn: &mut Self::Conn, timeout_ms: i64) -> Result<Option<__gos_sql_Notification>, errors::Error> { Err(__gos_sql_unsupported("poll_notification")) }
}
const __gos_sql_OP_OPEN: i64 = 0
const __gos_sql_OP_CLOSE: i64 = 1
const __gos_sql_OP_PREPARE: i64 = 2
const __gos_sql_OP_STMT_EXECUTE: i64 = 3
const __gos_sql_OP_STMT_QUERY: i64 = 4
const __gos_sql_OP_STMT_CLOSE: i64 = 5
const __gos_sql_OP_ROWS_NEXT: i64 = 6
const __gos_sql_OP_ROWS_CLOSE: i64 = 7
const __gos_sql_OP_BEGIN_WITH: i64 = 8
const __gos_sql_OP_COMMIT: i64 = 9
const __gos_sql_OP_ROLLBACK: i64 = 10
const __gos_sql_OP_TX_EXECUTE: i64 = 11
const __gos_sql_OP_TX_EXECUTE_PARAMS: i64 = 12
const __gos_sql_OP_TX_QUERY_PARAMS: i64 = 13
const __gos_sql_OP_PING: i64 = 14
const __gos_sql_OP_SET_BUSY_TIMEOUT: i64 = 15
const __gos_sql_OP_INTERRUPT: i64 = 16
const __gos_sql_OP_COPY_IN: i64 = 17
const __gos_sql_OP_COPY_OUT: i64 = 18
const __gos_sql_OP_LISTEN: i64 = 19
const __gos_sql_OP_UNLISTEN: i64 = 20
const __gos_sql_OP_POLL_NOTIFICATION: i64 = 21
const __gos_sql_SHARDS: i64 = 64
/// A driver's live connections, statements, or result sets by handle, spread
/// over shards each with its own lock. A call on one handle locks and copies
/// only its shard, so calls on different handles neither wait on each other
/// nor pay for how many others are open.
struct __gos_sql_Store<T> {
    shards: Vec<sync::MutexCell<Map<i64, T>>>
}
fn __gos_sql_store<T>() -> __gos_sql_Store<T> {
    let mut shards: Vec<sync::MutexCell<Map<i64, T>>> = #[]
    for _ in 0..__gos_sql_SHARDS {
        shards.push(sync::MutexCell::new({}))
    }
    __gos_sql_Store { shards: shards }
}
fn __gos_sql_shard<T>(store: __gos_sql_Store<T>, k: i64) -> sync::MutexCell<Map<i64, T>> {
    store.shards[k.rem_euclid(__gos_sql_SHARDS)]
}
fn __gos_sql_take<T>(store: __gos_sql_Store<T>, k: i64) -> Option<T> {
    let mut out = None
    __gos_sql_shard(store, k).update(|mut m| {
        out = m.remove(k)
        m
    })
    out
}
fn __gos_sql_put<T>(store: __gos_sql_Store<T>, k: i64, v: T) -> () {
    __gos_sql_shard(store, k).update(|mut m| {
        m[k] = v
        m
    })
}
fn __gos_sql_find<T>(store: __gos_sql_Store<T>, k: i64) -> Option<T> {
    __gos_sql_shard(store, k).with(|m| m.get(k))
}
fn __gos_sql_native_fail(h: i64, e: errors::Error) -> i64 {
    __gos_sql_native_set_error(h, f"{e}")
    -1
}
fn __gos_sql_native_params(h: i64) -> Vec<__gos_sql_Value> {
    let mut out: Vec<__gos_sql_Value> = #[]
    for i in 0..__gos_sql_native_param_count(h) {
        let p = __gos_sql_native_param(h, i)
        let kind = __gos_sql_native_value_kind(p)
        out.push(if kind == 1 {
            __gos_sql_Value::Bool(__gos_sql_native_value_int_of(p) != 0)
        } else if kind == 2 {
            __gos_sql_Value::Int(__gos_sql_native_value_int_of(p))
        } else if kind == 3 {
            __gos_sql_Value::Float(__gos_sql_native_value_float_of(p))
        } else if kind == 4 {
            __gos_sql_Value::Text(__gos_sql_native_value_text_of(p))
        } else if kind == 5 {
            __gos_sql_Value::Blob(__gos_sql_native_value_blob_of(p))
        } else {
            __gos_sql_Value::Null
        })
    }
    out
}
fn __gos_sql_native_value(v: __gos_sql_Value) -> i64 {
    match v {
        __gos_sql_Value::Null => __gos_sql_native_value_null()
        __gos_sql_Value::Bool(b) => __gos_sql_native_value_bool(b)
        __gos_sql_Value::Int(n) => __gos_sql_native_value_int(n)
        __gos_sql_Value::Float(f) => __gos_sql_native_value_float(f)
        __gos_sql_Value::Text(s) => __gos_sql_native_value_text(s)
        __gos_sql_Value::Blob(b) => __gos_sql_native_value_blob(b)
    }
}
fn __gos_sql_isolation(code: i64) -> __gos_sql_IsolationLevel {
    if code == 1 { return __gos_sql_IsolationLevel::ReadUncommitted }
    if code == 2 { return __gos_sql_IsolationLevel::ReadCommitted }
    if code == 3 { return __gos_sql_IsolationLevel::RepeatableRead }
    if code == 4 { return __gos_sql_IsolationLevel::Serializable }
    __gos_sql_IsolationLevel::Default
}
/// Runs a driver's ops for the runtime. Each connection, statement, and
/// result set lives in its own map, taken out for the call that uses it and
/// put back when the call ends, a panic included, so a slow call on one does
/// not hold up the others and a failed one leaves it in place.
struct __gos_sql_Adapter<D: __gos_sql_Driver> {
    driver: D
    conns: __gos_sql_Store<D::Conn>
    stmts: __gos_sql_Store<D::Stmt>
    rows: __gos_sql_Store<D::Rows>
    tx_conns: __gos_sql_Store<i64>
    rows_stmts: __gos_sql_Store<D::Stmt>
}
impl<D: __gos_sql_Driver> __gos_sql_Adapter<D> {
    fn dispatch(&self, op: i64, h: i64) -> i64 {
        if op == __gos_sql_OP_OPEN { return self.open(h) }
        if op == __gos_sql_OP_CLOSE { return self.close(h) }
        if op == __gos_sql_OP_PREPARE { return self.prepare(h) }
        if op == __gos_sql_OP_STMT_EXECUTE { return self.stmt_execute(h) }
        if op == __gos_sql_OP_STMT_QUERY { return self.stmt_query(h) }
        if op == __gos_sql_OP_STMT_CLOSE { return self.stmt_close(h) }
        if op == __gos_sql_OP_ROWS_NEXT { return self.rows_next(h) }
        if op == __gos_sql_OP_ROWS_CLOSE { return self.rows_close(h) }
        if op == __gos_sql_OP_BEGIN_WITH { return self.begin(h) }
        if op == __gos_sql_OP_COMMIT || op == __gos_sql_OP_ROLLBACK { return self.finish(h, op == __gos_sql_OP_COMMIT) }
        if op == __gos_sql_OP_TX_EXECUTE || op == __gos_sql_OP_TX_EXECUTE_PARAMS { return self.tx_execute(h) }
        if op == __gos_sql_OP_TX_QUERY_PARAMS { return self.tx_query(h) }
        if op == __gos_sql_OP_INTERRUPT { return 0 }
        self.on_conn(op, h)
    }
    fn open(&self, h: i64) -> i64 {
        match self.driver.open(__gos_sql_native_url(h)) {
            Ok(conn) => {
                __gos_sql_put(self.conns, h, conn)
                0
            }
            Err(e) => __gos_sql_native_fail(h, e)
        }
    }
    fn close(&self, h: i64) -> i64 {
        let mut ended: Vec<i64> = #[]
        for shard in self.tx_conns.shards {
            for (tx, conn) in shard.get() {
                if conn == h { ended.push(tx) }
            }
        }
        for tx in ended { let _ = __gos_sql_take(self.tx_conns, tx) }
        let Some(conn) = __gos_sql_take(self.conns, h) else { return 0 }
        match self.driver.close(conn) {
            Ok(()) => 0
            Err(e) => __gos_sql_native_fail(h, e)
        }
    }
    fn prepare(&self, h: i64) -> i64 {
        match self.prepare_on(__gos_sql_native_parent(h), __gos_sql_native_sql(h)) {
            Ok(stmt) => {
                __gos_sql_put(self.stmts, h, stmt)
                0
            }
            Err(e) => __gos_sql_native_fail(h, e)
        }
    }
    fn prepare_on(&self, c: i64, sql: String) -> Result<D::Stmt, errors::Error> {
        let Some(mut conn) = __gos_sql_take(self.conns, c) else { return Err(errors::new("connection is closed")) }
        defer __gos_sql_put(self.conns, c, conn)
        self.driver.prepare(&mut conn, sql)
    }
    fn report(&self, h: i64, done: Result<__gos_sql_ExecResult, errors::Error>) -> i64 {
        match done {
            Ok(r) => {
                if let Some(id) = r.last_insert_id { __gos_sql_native_set_last_insert_id(h, id) }
                r.rows_affected
            }
            Err(e) => __gos_sql_native_fail(h, e)
        }
    }
    fn stmt_execute(&self, h: i64) -> i64 {
        let Some(mut stmt) = __gos_sql_take(self.stmts, h) else { return __gos_sql_native_fail(h, errors::new("statement is closed")) }
        defer __gos_sql_put(self.stmts, h, stmt)
        self.report(h, self.driver.execute(&mut stmt, __gos_sql_native_params(h)))
    }
    fn emit(&self, out: i64, found: Result<D::Rows, errors::Error>) -> Result<(), errors::Error> {
        let rows = found?
        for name in self.driver.columns(rows) {
            __gos_sql_native_push_column(out, name)
        }
        __gos_sql_put(self.rows, out, rows)
        Ok(())
    }
    fn stmt_query(&self, h: i64) -> i64 {
        let Some(mut stmt) = __gos_sql_take(self.stmts, h) else { return __gos_sql_native_fail(h, errors::new("statement is closed")) }
        defer __gos_sql_put(self.stmts, h, stmt)
        match self.emit(__gos_sql_native_out_handle(h), self.driver.query(&mut stmt, __gos_sql_native_params(h))) {
            Ok(()) => 0
            Err(e) => __gos_sql_native_fail(h, e)
        }
    }
    fn stmt_close(&self, h: i64) -> i64 {
        if let Some(stmt) = __gos_sql_take(self.stmts, h) { self.driver.close_stmt(stmt) }
        0
    }
    fn rows_next(&self, h: i64) -> i64 {
        let Some(mut rows) = __gos_sql_take(self.rows, h) else { return 0 }
        defer __gos_sql_put(self.rows, h, rows)
        match self.driver.next_row(&mut rows) {
            Ok(Some(values)) => {
                for v in values {
                    __gos_sql_native_push_value(h, __gos_sql_native_value(v))
                }
                __gos_sql_native_row_ready(h)
                0
            }
            Ok(None) => 0
            Err(e) => __gos_sql_native_fail(h, e)
        }
    }
    fn rows_close(&self, h: i64) -> i64 {
        if let Some(rows) = __gos_sql_take(self.rows, h) { self.driver.close_rows(rows) }
        if let Some(stmt) = __gos_sql_take(self.rows_stmts, h) { self.driver.close_stmt(stmt) }
        0
    }
    fn begin(&self, h: i64) -> i64 {
        let c = __gos_sql_native_parent(h)
        let iso = __gos_sql_isolation(__gos_sql_native_iso(h))
        let Some(mut conn) = __gos_sql_take(self.conns, c) else { return __gos_sql_native_fail(h, errors::new("connection is closed")) }
        defer __gos_sql_put(self.conns, c, conn)
        match self.driver.begin(&mut conn, iso) {
            Ok(()) => {
                __gos_sql_put(self.tx_conns, h, c)
                0
            }
            Err(e) => __gos_sql_native_fail(h, e)
        }
    }
    fn finish(&self, h: i64, commit: bool) -> i64 {
        let Some(c) = __gos_sql_take(self.tx_conns, h) else { return __gos_sql_native_fail(h, errors::new("transaction is finished")) }
        let Some(mut conn) = __gos_sql_take(self.conns, c) else { return __gos_sql_native_fail(h, errors::new("connection is closed")) }
        defer __gos_sql_put(self.conns, c, conn)
        match if commit { self.driver.commit(&mut conn) } else { self.driver.rollback(&mut conn) } {
            Ok(()) => 0
            Err(e) => __gos_sql_native_fail(h, e)
        }
    }
    fn tx_conn(&self, h: i64) -> Result<i64, errors::Error> {
        match __gos_sql_find(self.tx_conns, h) {
            Some(c) => Ok(c)
            None => Err(errors::new("transaction is finished"))
        }
    }
    fn tx_execute(&self, h: i64) -> i64 {
        let prepared = match self.tx_conn(h) {
            Ok(c) => self.prepare_on(c, __gos_sql_native_sql(h))
            Err(e) => Err(e)
        }
        let mut stmt = match prepared {
            Ok(stmt) => stmt
            Err(e) => return __gos_sql_native_fail(h, e)
        }
        defer self.driver.close_stmt(stmt)
        self.report(h, self.driver.execute(&mut stmt, __gos_sql_native_params(h)))
    }
    fn tx_query(&self, h: i64) -> i64 {
        let prepared = match self.tx_conn(h) {
            Ok(c) => self.prepare_on(c, __gos_sql_native_sql(h))
            Err(e) => Err(e)
        }
        let mut stmt = match prepared {
            Ok(stmt) => stmt
            Err(e) => return __gos_sql_native_fail(h, e)
        }
        let out = __gos_sql_native_out_handle(h)
        let found = self.driver.query(&mut stmt, __gos_sql_native_params(h))
        match self.emit(out, found) {
            Ok(()) => {
                __gos_sql_put(self.rows_stmts, out, stmt)
                0
            }
            Err(e) => {
                self.driver.close_stmt(stmt)
                __gos_sql_native_fail(h, e)
            }
        }
    }
    fn on_conn(&self, op: i64, h: i64) -> i64 {
        let Some(mut conn) = __gos_sql_take(self.conns, h) else { return __gos_sql_native_fail(h, errors::new("connection is closed")) }
        defer __gos_sql_put(self.conns, h, conn)
        match self.conn_op(op, h, &mut conn) {
            Ok(n) => n
            Err(e) => __gos_sql_native_fail(h, e)
        }
    }
    fn conn_op(&self, op: i64, h: i64, conn: &mut D::Conn) -> Result<i64, errors::Error> {
        if op == __gos_sql_OP_PING {
            self.driver.ping(conn)?
            return Ok(0)
        }
        if op == __gos_sql_OP_SET_BUSY_TIMEOUT {
            self.driver.set_busy_timeout(conn, __gos_sql_native_timeout(h))?
            return Ok(0)
        }
        if op == __gos_sql_OP_COPY_IN {
            return self.driver.copy_in(conn, __gos_sql_native_sql(h), __gos_sql_native_data(h))
        }
        if op == __gos_sql_OP_COPY_OUT {
            let bytes = self.driver.copy_out(conn, __gos_sql_native_sql(h))?
            __gos_sql_native_emit_bytes(h, bytes)
            return Ok(0)
        }
        if op == __gos_sql_OP_LISTEN {
            self.driver.listen(conn, __gos_sql_native_channel(h))?
            return Ok(0)
        }
        if op == __gos_sql_OP_UNLISTEN {
            self.driver.unlisten(conn, __gos_sql_native_channel(h))?
            return Ok(0)
        }
        if op == __gos_sql_OP_POLL_NOTIFICATION {
            if let Some(n) = self.driver.poll_notification(conn, __gos_sql_native_timeout(h))? {
                __gos_sql_native_set_notification(h, n.channel, n.payload, n.process_id)
            }
            return Ok(0)
        }
        Err(errors::new(f"op {op} is not supported"))
    }
}
fn __gos_sql_register_native<D: __gos_sql_Driver>(name: String, driver: D) {
    let adapter = __gos_sql_Adapter {
        driver,
        conns: __gos_sql_store(),
        stmts: __gos_sql_store(),
        rows: __gos_sql_store(),
        tx_conns: __gos_sql_store(),
        rows_stmts: __gos_sql_store(),
    }
    __gos_sql_register_dispatch_raw(name, |op: i64, h: i64| adapter.dispatch(op, h))
}
"#;

/// Real-struct + wrapper source for the request/response-integrated
/// `std::http::{csrf, session, form, multipart}` surface. Pure
/// composition over the already-wired csrf / session / cookie / aead /
/// hmac / hex / url primitives, so it lowers natively on every tier.
const HTTP_SECURITY_WRAPPERS: &str = r#"
// ---- shared helpers ----
fn __gos_http_header_lookup(headers: [(String, String)], name: String) -> String {
    let target = name.to_lowercase()
    let mut found = ""
    for (k, v) in headers {
        if k.to_lowercase() == target { found = v }
    }
    found
}
fn __gos_http_bytes_to_str(b: [u8]) -> String {
    let mut buf = bytes::Buffer::new()
    for x in b { buf.push(x) }
    buf.to_string()
}
// ---- form (application/x-www-form-urlencoded) ----
struct __gos_http_form_Form { pairs: Vec<(String, String)> }
fn __gos_http_form_parse(body: String) -> __gos_http_form_Form {
    let mut pairs: Vec<(String, String)> = Vec::from([])
    let raw_pairs: Vec<String> = body.split("&")
    for pair in raw_pairs {
        let p: String = pair
        if p == "" { continue }
        match p.split_once("=") {
            Some((k, v)) => pairs.push((url::query_unescape(k), url::query_unescape(v))),
            None => pairs.push((url::query_unescape(p), "")),
        }
    }
    __gos_http_form_Form { pairs: pairs }
}
fn __gos_http_form_get(form: __gos_http_form_Form, name: String) -> String {
    for (k, v) in form.pairs {
        if k == name { return v }
    }
    ""
}
fn __gos_http_form_get_all(form: __gos_http_form_Form, name: String) -> Vec<String> {
    let mut out: Vec<String> = Vec::from([])
    for (k, v) in form.pairs {
        if k == name { out.push(v) }
    }
    out
}
fn __gos_http_form_has(form: __gos_http_form_Form, name: String) -> bool {
    for (k, _v) in form.pairs {
        if k == name { return true }
    }
    false
}
fn __gos_http_form_count(form: __gos_http_form_Form) -> i64 {
    form.pairs.len()
}

// ---- multipart (multipart/form-data, RFC 7578) ----
struct __gos_http_multipart_Part {
    name: String,
    filename: String,
    content_type: String,
    content: Vec<u8>,
}
fn __gos_http_multipart_boundary(content_type: String) -> String {
    match content_type.split_once("boundary=") {
        Some((_, rest)) => {
            let raw = match rest.split_once(";") {
                Some((b, _)) => b,
                None => rest,
            }
            raw.trim_matches("\"")
        },
        None => "",
    }
}
fn __gos_http_multipart_header_value(head: String, key: String) -> String {
    let target = key.to_lowercase()
    let lines: Vec<String> = head.lines()
    for line in lines {
        let l: String = line
        match l.split_once(":") {
            Some((k, v)) => {
                if k.trim().to_lowercase() == target { return v.trim() }
            },
            None => {},
        }
    }
    ""
}
fn __gos_http_multipart_disp_param(disp: String, key: String) -> String {
    let needle = key.clone() + "=\""
    match disp.split_once(needle) {
        Some((_, rest)) => {
            match rest.split_once("\"") {
                Some((val, _)) => val,
                None => "",
            }
        },
        None => "",
    }
}
fn __gos_http_multipart_find(body: [u8], needle: Vec<u8>, from: i64) -> i64 {
    if from >= body.len() { return -1 }
    match bytes::index_of(body[from..body.len()].to_vec(), needle) {
        Some(at) => from + at,
        None => -1,
    }
}
fn __gos_http_multipart_parse(body: [u8], boundary: String) -> Vec<__gos_http_multipart_Part> {
    let delim: Vec<u8> = ("--" + boundary).bytes()
    let blank: Vec<u8> = "\r\n\r\n".bytes()
    let mut parts: Vec<__gos_http_multipart_Part> = Vec::from([])
    let mut at = __gos_http_multipart_find(body, delim, 0)
    while at >= 0 {
        let start = at + delim.len()
        if start + 1 < body.len() && body[start] == 45 && body[start + 1] == 45 { break }
        let next = __gos_http_multipart_find(body, delim, start)
        let end = if next < 0 { body.len() } else { next }
        let head_end = __gos_http_multipart_find(body, blank, start)
        if head_end >= 0 && head_end + 4 <= end {
            let head = __gos_http_bytes_to_str(body[start..head_end].to_vec())
            let mut content_end = end
            if content_end >= head_end + 6 && body[content_end - 2] == 13 && body[content_end - 1] == 10 {
                content_end -= 2
            }
            let disp = __gos_http_multipart_header_value(head, "content-disposition")
            parts.push(__gos_http_multipart_Part {
                name: __gos_http_multipart_disp_param(disp, "name"),
                filename: __gos_http_multipart_disp_param(disp, "filename"),
                content_type: __gos_http_multipart_header_value(head, "content-type"),
                content: body[head_end + 4..content_end].to_vec(),
            })
        }
        at = next
    }
    parts
}
fn __gos_http_request_form_file(r: http::Request, name: String) -> Option<__gos_http_multipart_Part> {
    let ct = __gos_http_header_lookup(r.headers, "content-type")
    let boundary = __gos_http_multipart_boundary(ct)
    if boundary == "" { return None }
    let parts = __gos_http_multipart_parse(r.raw_body, boundary)
    for p in parts {
        if p.name == name && p.filename != "" { return Some(p) }
    }
    None
}

"#;
