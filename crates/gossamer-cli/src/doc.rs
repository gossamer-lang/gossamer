//! `gos doc` - rustdoc-style HTML renderer plus the plain-text
//! fallback. Kept in its own module so `main.rs` stays under the
//! 2000-line hard limit defined in `GUIDELINES.md`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

use crate::paths::read_source;

/// Separates the generated head of a stdlib/language doc page from
/// hand-maintained prose. `--emit-stdlib` rewrites only the head and
/// keeps everything from the marker onward; `--check` compares only
/// the head, so extended documentation lives in the page without
/// tripping the drift gate.
pub(crate) const HANDWRITTEN_MARKER: &str =
    "<!-- hand-maintained from here: preserved by `gos doc --emit-stdlib` -->";

/// Portion of a docs page above the handwritten marker (the whole
/// page when no marker is present).
fn generated_head(page: &str) -> &str {
    page.split(HANDWRITTEN_MARKER).next().unwrap_or(page)
}

/// Generated body joined with the on-disk page's handwritten tail.
/// The marker starts its own Markdown block, so the join always
/// leaves one blank line between the two halves.
fn merge_handwritten(body: &str, on_disk: &str) -> String {
    on_disk.find(HANDWRITTEN_MARKER).map_or_else(
        || body.to_string(),
        |idx| {
            format!(
                "{}\n\n{}",
                body.trim_end(),
                without_copied_api_table(&on_disk[idx..])
            )
        },
    )
}

/// Heading of the item table pages once carried by hand; the generated head
/// now holds the table, so a copy in the handwritten tail is dropped.
const COPIED_API_HEADING: &str = "## API details and source";

/// `tail` without its hand-kept copy of the item table, which runs from its
/// heading to the next section.
fn without_copied_api_table(tail: &str) -> String {
    let Some(start) = tail.find(COPIED_API_HEADING) else {
        return tail.to_string();
    };
    let rest = &tail[start + COPIED_API_HEADING.len()..];
    let end = rest
        .find("\n## ")
        .map_or(tail.len(), |i| start + COPIED_API_HEADING.len() + i + 1);
    format!("{}{}", &tail[..start], &tail[end..])
        .trim_end()
        .to_string()
        + "\n"
}

/// The item table of a stdlib module page: every item the manifest lists,
/// with the signature the checker holds for a function.
fn api_table(module_path: &str) -> String {
    let mut items: Vec<&gossamer_std::registry::StdItem> = Vec::new();
    for module in gossamer_std::manifest::ALL_MODULES
        .iter()
        .filter(|m| m.path == module_path)
    {
        for item in module.public_items() {
            if !items.iter().any(|seen| seen.name == item.name) {
                items.push(item);
            }
        }
    }
    if items.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Items\n\n| Item | Signature | Description |\n|---|---|---|\n");
    for item in items {
        let signature =
            gossamer_types::stdlib_signatures::function_signature(module_path, item.name)
                .map_or_else(
                    || format!("{} {}", item_kind_tag(item.kind), item.name),
                    str::to_string,
                );
        out.push_str(&format!(
            "| `{}` | `{}` | {} |\n",
            item.name,
            signature,
            gossamer_std::manifest::escape_table_cell(item.doc)
        ));
    }
    out
}

/// Library paths a module summary or item description names in backticks
/// that the manifest does not declare, as `(module, path)`. A path counts as
/// a library path when its head names a module; it resolves when what follows
/// the module is empty or begins with one of that module's items.
fn unresolved_doc_paths() -> Vec<(&'static str, String)> {
    unresolved_doc_paths_in(gossamer_std::manifest::ALL_MODULES)
}

fn unresolved_doc_paths_in(
    modules: &[gossamer_std::registry::StdModule],
) -> Vec<(&'static str, String)> {
    let items_of = |candidates: &[&str], name: &str| {
        modules
            .iter()
            .filter(|m| candidates.contains(&m.path))
            .any(|m| m.items.iter().any(|item| item.name == name))
    };
    let resolves = |path: &str| -> Option<bool> {
        let segments: Vec<&str> = path.split("::").collect();
        let segments = segments.strip_prefix(&["std"]).unwrap_or(&segments);
        for split in (1..=segments.len()).rev() {
            let head = segments[..split].join("::");
            let candidates: Vec<&str> = modules
                .iter()
                .map(|m| m.path)
                .filter(|p| {
                    p.strip_prefix("std::") == Some(head.as_str())
                        || p.ends_with(&format!("::{head}"))
                })
                .collect();
            if candidates.is_empty() {
                continue;
            }
            return Some(match segments.get(split) {
                None => true,
                Some(item) => items_of(&candidates, item),
            });
        }
        None
    };
    let mut unresolved = Vec::new();
    for module in modules {
        let texts = std::iter::once(module.summary).chain(module.items.iter().map(|i| i.doc));
        for text in texts {
            for code in text.split('`').skip(1).step_by(2) {
                for token in
                    code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
                {
                    let is_path = token.contains("::")
                        && token.starts_with(|c: char| c.is_ascii_lowercase())
                        && !token.ends_with(':');
                    if is_path && resolves(token) == Some(false) {
                        unresolved.push((module.path, token.to_string()));
                    }
                }
            }
        }
    }
    unresolved.sort();
    unresolved.dedup();
    unresolved
}

/// Every stdlib page: the manifest's head, then the generated item table.
fn stdlib_pages() -> Vec<(String, String)> {
    let paths: std::collections::HashMap<String, &str> = gossamer_std::manifest::ALL_MODULES
        .iter()
        .map(|m| (gossamer_std::manifest::module_slug(m.path), m.path))
        .collect();
    gossamer_std::manifest::render_all_docs()
        .into_iter()
        .map(|(slug, head)| {
            let table = paths
                .get(&slug)
                .map(|path| api_table(path))
                .unwrap_or_default();
            let body = if table.is_empty() {
                head
            } else {
                format!("{}\n\n{table}", head.trim_end())
            };
            (slug, body)
        })
        .collect()
}

/// A page under `dir` that `--emit-stdlib` once wrote and no longer
/// produces: it opens with the generated `heading` (`` # `std:: `` or
/// `` # `lang:: ``) and its slug is not among `live`, the pages this
/// command writes and the pages `gos feature-status` expects for its
/// entries.
struct StalePage {
    path: PathBuf,
    /// Prose below [`HANDWRITTEN_MARKER`], which is never removed for the
    /// author: the page is reported instead.
    handwritten: bool,
}

/// The slugs of `pages` and of the pages `gos feature-status` expects for its
/// entries under `prefix`.
fn live_slugs(prefix: &str, pages: &[(String, String)]) -> Vec<String> {
    pages
        .iter()
        .map(|(slug, _)| slug.clone())
        .chain(
            gossamer_std::manifest::FEATURE_STATUS
                .iter()
                .filter_map(|feature| feature.path.strip_prefix(prefix))
                .map(|rest| rest.replace("::", "_")),
        )
        .collect()
}

/// Removes each stale page that holds no hand-maintained prose, and names
/// the ones that do.
fn remove_stale_pages(stale: &[StalePage]) -> Result<()> {
    for page in stale {
        if page.handwritten {
            outln!(
                "doc: {} is no longer generated and keeps hand-maintained prose; \
                 remove it or move the prose",
                page.path.display()
            );
        } else {
            fs::remove_file(&page.path)
                .with_context(|| format!("removing {}", page.path.display()))?;
            outln!(
                "doc: removed {}, which nothing generates any more",
                page.path.display()
            );
        }
    }
    Ok(())
}

fn stale_pages(dir: &Path, heading: &str, live: &[String]) -> Vec<StalePage> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut stale: Vec<StalePage> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .filter(|path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| !live.iter().any(|slug| slug == stem))
        })
        .filter_map(|path| {
            let page = fs::read_to_string(&path).ok()?;
            page.starts_with(heading).then(|| StalePage {
                handwritten: page.contains(HANDWRITTEN_MARKER),
                path,
            })
        })
        .collect();
    stale.sort_by(|a, b| a.path.cmp(&b.path));
    stale
}

/// Emits one Markdown page per stdlib module under `out_dir`, plus
/// one page per documented language feature under a sibling
/// `language/` directory derived from `out_dir`'s parent. Both
/// surfaces carry a lifecycle marker only for experimental entries.
///
/// When `check` is true, no files are written; instead the
/// committed pages are compared against the would-be output
/// and a mismatch returns an error (non-zero exit suitable
/// for CI). The check covers both the stdlib and language
/// directories, and a generated page no module or feature produces
/// any more is drift too. Emitting removes such a page unless it holds
/// hand-maintained prose, which it names instead.
pub(crate) fn cmd_emit_stdlib(out_dir: &Path, check: bool) -> Result<()> {
    let stdlib_pages = stdlib_pages();
    let mut language_pages = gossamer_std::manifest::render_all_language_docs();
    // The trait catalog is rendered from `gossamer_types::BUILTIN_TRAITS`
    // rather than from the feature manifest, so the page and the checker
    // cannot disagree about which traits exist or what an `impl` may define.
    language_pages.push((
        "builtin_traits".to_string(),
        gossamer_types::render_builtin_traits_markdown(),
    ));
    let language_dir = out_dir.parent().map_or_else(
        || Path::new("language").to_path_buf(),
        |p| p.join("language"),
    );
    let mut stale = stale_pages(out_dir, "# `std::", &live_slugs("std::", &stdlib_pages));
    stale.extend(stale_pages(
        &language_dir,
        "# `lang::",
        &live_slugs("lang::", &language_pages),
    ));
    if check {
        let mut drift: Vec<String> = unresolved_doc_paths()
            .into_iter()
            .map(|(module, path)| format!("{module} names `{path}`, which no module declares"))
            .collect();
        for (slug, body) in &stdlib_pages {
            let path = out_dir.join(format!("{slug}.md"));
            let on_disk = fs::read_to_string(&path).unwrap_or_default();
            if generated_head(&on_disk).trim_end() != body.trim_end() {
                drift.push(format!("{}", path.display()));
            }
        }
        for (slug, body) in &language_pages {
            let path = language_dir.join(format!("{slug}.md"));
            let on_disk = fs::read_to_string(&path).unwrap_or_default();
            if generated_head(&on_disk).trim_end() != body.trim_end() {
                drift.push(format!("{}", path.display()));
            }
        }
        drift.extend(
            stale
                .iter()
                .map(|page| format!("{} (nothing generates it any more)", page.path.display())),
        );
        let total = stdlib_pages.len() + language_pages.len();
        if drift.is_empty() {
            outln!("doc: stdlib + language docs in sync ({total} pages)");
            Ok(())
        } else {
            Err(anyhow!(
                "stdlib/language docs drift detected ({} files): {}",
                drift.len(),
                drift.join(", ")
            ))
        }
    } else {
        fs::create_dir_all(out_dir).with_context(|| format!("creating {}", out_dir.display()))?;
        fs::create_dir_all(&language_dir)
            .with_context(|| format!("creating {}", language_dir.display()))?;
        for (slug, body) in &stdlib_pages {
            let path = out_dir.join(format!("{slug}.md"));
            let on_disk = fs::read_to_string(&path).unwrap_or_default();
            fs::write(&path, merge_handwritten(body, &on_disk))
                .with_context(|| format!("writing {}", path.display()))?;
        }
        for (slug, body) in &language_pages {
            let path = language_dir.join(format!("{slug}.md"));
            let on_disk = fs::read_to_string(&path).unwrap_or_default();
            fs::write(&path, merge_handwritten(body, &on_disk))
                .with_context(|| format!("writing {}", path.display()))?;
        }
        remove_stale_pages(&stale)?;
        outln!(
            "doc: wrote {} stdlib pages to {}, {} language pages to {}",
            stdlib_pages.len(),
            out_dir.display(),
            language_pages.len(),
            language_dir.display(),
        );
        Ok(())
    }
}

/// Kind tag rendered next to a stdlib item.
fn item_kind_tag(kind: gossamer_std::registry::StdItemKind) -> &'static str {
    use gossamer_std::registry::StdItemKind;
    match kind {
        StdItemKind::Function => "fn",
        StdItemKind::Type => "type",
        StdItemKind::Trait => "trait",
        StdItemKind::Builtin => "builtin",
        StdItemKind::Const => "const",
    }
}

/// True when `arg` names the standard library rather than a file on
/// disk: bare `std`, or a `std::`-rooted module or item path.
pub(crate) fn is_stdlib_query(arg: &Path) -> bool {
    let Some(text) = arg.to_str() else {
        return false;
    };
    (text == "std" || text.starts_with("std::")) && !arg.exists()
}

/// Prints the stdlib listing `query` names: every module for `std`,
/// a module's exports for `std::strings`, or one item's
/// documentation for `std::strings::trim`.
pub(crate) fn cmd_doc_std(query: &str) -> Result<()> {
    use gossamer_std::registry;

    if query == "std" {
        let modules: Vec<_> = registry::modules()
            .iter()
            .filter(|module| !module.is_retired())
            .collect();
        outln!("# Standard library ({} modules)", modules.len());
        for module in modules {
            outln!("- {} - {}", module.path, module.summary);
        }
        outln!();
        outln!("`gos doc std::<module>` lists a module's exports.");
        return Ok(());
    }

    if let Some(module) = registry::module(query) {
        outln!("# {} - {}", module.path, module.summary);
        for item in module.public_items() {
            outln!(
                "- {} {}::{} - {}",
                item_kind_tag(item.kind),
                module.path,
                item.call_name(),
                item.doc
            );
        }
        return Ok(());
    }

    // A macro is listed and called as `name!`, so that spelling resolves too.
    let query = query
        .strip_suffix('!')
        .map_or(query, |base| match registry::item(base) {
            Some((_, item)) if matches!(item.kind, registry::StdItemKind::Builtin) => base,
            _ => query,
        });
    if let Some((module, item)) = registry::item(query) {
        outln!(
            "# {} {}::{}",
            item_kind_tag(item.kind),
            module.path,
            item.call_name()
        );
        outln!("{}", item.doc);
        if item.kind == registry::StdItemKind::Type
            && let Some(outline) =
                gossamer_parse::autoderive::stdlib_wrapper_type_outline(module.path, item.name)
        {
            outln!();
            outln!("```gossamer");
            out!("{outline}");
            outln!("```");
        }
        return Ok(());
    }

    // A path that only groups modules (`std::crypto`, `std::encoding`) lists
    // the modules under it.
    let prefix = format!("{query}::");
    let nested: Vec<_> = registry::modules()
        .iter()
        .filter(|module| module.path.starts_with(&prefix) && !module.is_retired())
        .collect();
    if !nested.is_empty() {
        outln!("# {query} ({} modules)", nested.len());
        for module in nested {
            outln!("- {} - {}", module.path, module.summary);
        }
        outln!();
        outln!("`gos doc {query}::<module>` lists a module's exports.");
        return Ok(());
    }

    Err(anyhow!(
        "no stdlib module or item named `{query}`; `gos doc std` lists the modules"
    ))
}

pub(crate) fn cmd_doc(file: &Path, html_out: Option<&std::path::Path>) -> Result<()> {
    let source = read_source(file)?;
    let mut map = gossamer_lex::SourceMap::new();
    let file_id = map.add_file(file.to_string_lossy().into_owned(), source.clone());
    let (sf, diags) = gossamer_parse::parse_source_file(&source, file_id);
    if !diags.is_empty() {
        let render_opts = gossamer_diagnostics::RenderOptions {
            colour: crate::paths::stderr_supports_colour(),
        };
        for diag in &diags {
            let structured = diag.to_diagnostic();
            eprintln!(
                "{}",
                gossamer_diagnostics::render(&structured, &map, render_opts)
            );
        }
        return Err(anyhow!("parse errors"));
    }
    // A type's in-body methods document as the `impl` blocks they stand for.
    let mut sf = sf;
    let _ = gossamer_parse::desugar_type_bodies(&mut sf);
    let entries = collect_doc_entries(&sf, &source);
    if let Some(path) = html_out {
        let html = render_doc_html(file, &entries);
        fs::write(path, html).with_context(|| format!("writing {}", path.display()))?;
        outln!("doc: wrote {} items to {}", entries.len(), path.display());
    } else {
        outln!("# Items in {}", file.display());
        for entry in &entries {
            outln!("- {} {}", entry.kind, entry.name);
        }
    }
    Ok(())
}

/// One item surfaced to `gos doc` - kind tag, display name,
/// signature line, and leading doc-comment text.
struct DocEntry {
    /// Kind tag: `fn` / `struct` / `enum` / `trait` / `impl` /
    /// `type` / `const` / `static` / `mod`.
    kind: &'static str,
    /// Unqualified display name.
    name: String,
    /// First line of the source signature, stripped of the body.
    signature: String,
    /// Doc-comment text gathered from consecutive `//` lines
    /// directly above the item.
    doc: String,
}

fn collect_doc_entries(sf: &gossamer_ast::SourceFile, source: &str) -> Vec<DocEntry> {
    let mut entries = Vec::new();
    for item in &sf.items {
        let entry = match &item.kind {
            gossamer_ast::ItemKind::Fn(decl) => Some(("fn", decl.name.name.clone())),
            gossamer_ast::ItemKind::Struct(decl) => Some(("struct", decl.name.name.clone())),
            gossamer_ast::ItemKind::Enum(decl) => Some(("enum", decl.name.name.clone())),
            gossamer_ast::ItemKind::Trait(decl) => Some(("trait", decl.name.name.clone())),
            gossamer_ast::ItemKind::Impl(_) => Some(("impl", String::from("<impl>"))),
            gossamer_ast::ItemKind::TypeAlias(decl) => Some(("type", decl.name.name.clone())),
            gossamer_ast::ItemKind::Const(decl) => Some(("const", decl.name.name.clone())),
            gossamer_ast::ItemKind::Static(decl) => Some(("static", decl.name.name.clone())),
            gossamer_ast::ItemKind::Mod(decl) => Some(("mod", decl.name.name.clone())),
            gossamer_ast::ItemKind::AttrItem(_) => None,
        };
        if let Some((kind, name)) = entry {
            let signature = extract_signature(source, item.span);
            let doc = extract_doc_comment(source, item.span);
            entries.push(DocEntry {
                kind,
                name,
                signature,
                doc,
            });
        }
    }
    entries
}

/// Returns the source text of an item's signature - everything
/// from the item's starting offset up to the first `{` or `;` that
/// terminates the header. Used for HTML rendering so the reader
/// sees the real declaration, not a reconstruction.
fn extract_signature(source: &str, span: gossamer_lex::Span) -> String {
    let start = span.start as usize;
    let end = (span.end as usize).min(source.len());
    let slice = &source[start..end];
    let cut = slice
        .find('{')
        .or_else(|| slice.find(';'))
        .unwrap_or(slice.len());
    slice[..cut].trim().to_string()
}

/// Walks backwards from `span.start` collecting the consecutive
/// block of `//` comment lines that precede the item - the
/// rustdoc equivalent of the `///` / `//!` doc attribute. A blank
/// line or non-comment line terminates the block. Returns the
/// joined comment body with each line's `// ` prefix stripped.
fn extract_doc_comment(source: &str, span: gossamer_lex::Span) -> String {
    let start = span.start as usize;
    let prefix = &source[..start.min(source.len())];
    let lines: Vec<&str> = prefix.lines().collect();
    let mut captured: Vec<&str> = Vec::new();
    for line in lines.iter().rev() {
        let trimmed = line.trim_start();
        if let Some(body) = trimmed.strip_prefix("//") {
            captured.push(body.strip_prefix(' ').unwrap_or(body));
        } else {
            break;
        }
    }
    captured.reverse();
    captured.join("\n")
}

/// Returns a stable HTML anchor id for `entry` - the shape is
/// `item-<kind>-<name>` so intra-doc links can target it
/// deterministically.
fn doc_anchor(entry: &DocEntry) -> String {
    format!("item-{}-{}", entry.kind, slugify(&entry.name))
}

/// Lowercases `name` and replaces non-alphanumeric runs with `-`
/// so the HTML `id` is URL-safe across every item kind.
fn slugify(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Replaces every `[name]` reference in `doc` with a link to the
/// matching item's anchor. Unmatched names are emitted as plain
/// text. Escapes every other `<` / `&` so the input body stays
/// HTML-safe.
fn render_doc_body(doc: &str, index: &std::collections::BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(doc.len() + 32);
    let mut cursor = 0;
    let bytes = doc.as_bytes();
    while let Some(rel_start) = doc[cursor..].find('[') {
        let start = cursor + rel_start;
        if let Some(rel_end) = doc[start + 1..].find(']') {
            let end = start + 1 + rel_end;
            let name = &doc[start + 1..end];
            if let Some(anchor) = index.get(name) {
                out.push_str(&html_escape(&doc[cursor..start]));
                out.push_str(&format!(
                    "<a href=\"#{anchor}\"><code>{}</code></a>",
                    html_escape(name)
                ));
                cursor = end + 1;
                continue;
            }
        }
        let _ = bytes;
        out.push_str(&html_escape(&doc[cursor..=start]));
        cursor = start + 1;
    }
    out.push_str(&html_escape(&doc[cursor..]));
    out
}

/// Renders a rustdoc-style HTML page: a kind-bucketed sidebar, a
/// client-side search box that filters the item list, per-item
/// anchors, syntax-highlighted signatures, and intra-doc links
/// for `[Name]` references that resolve to another item.
fn render_doc_html(source_path: &std::path::Path, entries: &[DocEntry]) -> String {
    let mut buckets: std::collections::BTreeMap<&str, Vec<&DocEntry>> =
        std::collections::BTreeMap::new();
    for entry in entries {
        buckets.entry(entry.kind).or_default().push(entry);
    }
    let mut index: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for entry in entries {
        index.insert(entry.name.clone(), doc_anchor(entry));
    }
    let title = html_escape(&source_path.display().to_string());
    let mut out = String::with_capacity(8192 + entries.len() * 256);
    out.push_str("<!doctype html>\n<html lang=\"en\"><head>\n");
    out.push_str("<meta charset=\"utf-8\">\n");
    out.push_str(&format!("<title>gos doc - {title}</title>\n"));
    out.push_str("<style>\n");
    out.push_str(DOC_CSS);
    out.push_str("</style>\n</head><body>\n");
    out.push_str("<aside id=\"sidebar\"><h2>Items</h2>\n<input id=\"q\" type=\"search\" placeholder=\"Search…\" autofocus>\n<ul id=\"index\">\n");
    for (kind, group) in &buckets {
        out.push_str(&format!(
            "<li class=\"kind-header\">{} ({})</li>\n",
            html_escape(kind),
            group.len()
        ));
        for entry in group {
            out.push_str(&format!(
                "<li class=\"entry\" data-name=\"{}\"><a href=\"#{}\"><code>{}</code></a></li>\n",
                html_escape(&entry.name.to_lowercase()),
                doc_anchor(entry),
                html_escape(&entry.name),
            ));
        }
    }
    out.push_str("</ul></aside>\n<main>\n");
    out.push_str(&format!("<h1>{title}</h1>\n"));
    out.push_str(&format!(
        "<p class=\"summary\">{} item(s) in this source file.</p>\n",
        entries.len()
    ));
    for (kind, group) in &buckets {
        out.push_str(&format!(
            "<section class=\"kind-section\"><h2 id=\"section-{kind}\">{} · <span class=\"count\">{}</span></h2>\n",
            html_escape(kind),
            group.len(),
            kind = html_escape(kind),
        ));
        for entry in group {
            let anchor = doc_anchor(entry);
            out.push_str(&format!(
                "<article class=\"item\" id=\"{anchor}\">\n\
                 <h3><span class=\"kind-tag\">{}</span> <code>{}</code></h3>\n\
                 <pre class=\"sig\">{}</pre>\n",
                html_escape(entry.kind),
                html_escape(&entry.name),
                html_escape(&entry.signature),
            ));
            if !entry.doc.is_empty() {
                out.push_str(&format!(
                    "<div class=\"doc\"><pre>{}</pre></div>\n",
                    render_doc_body(&entry.doc, &index),
                ));
            }
            out.push_str("</article>\n");
        }
        out.push_str("</section>\n");
    }
    out.push_str("</main>\n");
    out.push_str("<script>\n");
    out.push_str(DOC_JS);
    out.push_str("</script>\n</body></html>\n");
    out
}

const DOC_CSS: &str = "\
* { box-sizing: border-box; }\n\
body { font: 14px/1.55 system-ui, sans-serif; color: #1a1a1a; margin: 0; background: #fafafa; }\n\
aside#sidebar { position: fixed; top: 0; left: 0; bottom: 0; width: 260px; padding: 1.25rem 1rem; background: #fff; border-right: 1px solid #e5e5e5; overflow-y: auto; }\n\
aside#sidebar h2 { font-size: 11px; text-transform: uppercase; letter-spacing: .08em; color: #777; margin: 0 0 .75rem; }\n\
aside#sidebar input { width: 100%; padding: .4rem .6rem; border: 1px solid #ccc; border-radius: 4px; font: inherit; margin-bottom: .75rem; }\n\
aside#sidebar ul#index { list-style: none; padding: 0; margin: 0; }\n\
aside#sidebar li.kind-header { font-size: 11px; text-transform: uppercase; letter-spacing: .05em; color: #999; margin: .75rem 0 .25rem; }\n\
aside#sidebar li.entry { margin: .1rem 0; }\n\
aside#sidebar li.entry a { text-decoration: none; color: #0550ae; }\n\
aside#sidebar li.entry a:hover { text-decoration: underline; }\n\
aside#sidebar li.entry.hidden { display: none; }\n\
main { margin-left: 260px; padding: 2rem 2.5rem; max-width: 820px; }\n\
h1 { border-bottom: 1px solid #ddd; padding-bottom: .5rem; margin-top: 0; font-size: 22px; }\n\
p.summary { color: #555; }\n\
section.kind-section h2 { margin-top: 2rem; font-size: 15px; color: #444; }\n\
section.kind-section h2 .count { color: #999; font-weight: normal; font-size: 12px; }\n\
article.item { border-top: 1px solid #e5e5e5; padding: 1rem 0; }\n\
article.item h3 { margin: 0 0 .5rem; font-size: 16px; font-weight: 500; }\n\
article.item .kind-tag { color: #888; font-size: 11px; text-transform: uppercase; letter-spacing: .05em; margin-right: .35rem; }\n\
article.item code { background: #f0f3f7; padding: .1rem .35rem; border-radius: 3px; font: 13px/1.4 ui-monospace, Menlo, monospace; }\n\
article.item pre.sig { background: #f6f8fa; border: 1px solid #e5e5e5; border-radius: 4px; padding: .6rem .8rem; margin: 0 0 .75rem; font: 13px/1.4 ui-monospace, Menlo, monospace; overflow-x: auto; white-space: pre-wrap; }\n\
article.item .doc pre { background: none; padding: 0; margin: 0; font: inherit; white-space: pre-wrap; }\n\
article.item .doc a code { background: none; color: #0550ae; padding: 0; }\n\
";

const DOC_JS: &str = "\
const q = document.getElementById('q');\n\
const entries = document.querySelectorAll('aside#sidebar li.entry');\n\
q.addEventListener('input', () => {\n\
  const needle = q.value.trim().toLowerCase();\n\
  entries.forEach(li => {\n\
    const name = li.getAttribute('data-name') || '';\n\
    if (!needle || name.indexOf(needle) !== -1) {\n\
      li.classList.remove('hidden');\n\
    } else {\n\
      li.classList.add('hidden');\n\
    }\n\
  });\n\
});\n\
";

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use gossamer_std::registry::{StdItem, StdItemKind, StdModule};

    use super::unresolved_doc_paths_in;

    #[test]
    fn a_description_naming_an_undeclared_item_is_reported() {
        let modules = [StdModule {
            path: "std::compress::gzip",
            summary: "gzip encoder and decoder.",
            items: &[StdItem {
                name: "encode",
                kind: StdItemKind::Function,
                doc: "Compresses at a `gzip::Level`; see `gzip::encode` and `compress::gzip`.",
            }],
        }];
        assert_eq!(
            unresolved_doc_paths_in(&modules),
            vec![("std::compress::gzip", "gzip::Level".to_string())]
        );
    }
}
