use std::path::{Path, PathBuf};

/// A byte range of an assembled unit and the file its bytes were read
/// from. Bodies are inlined verbatim - `neutralize_external_mod_decls`
/// blanks a declaration in place rather than resizing it - so a position
/// `p` inside `start..end` sits at `origin_start + (p - start)` in
/// `origin`, which is what maps a diagnostic back to the file the user
/// wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundledSpan {
    /// First byte of the region in the bundled text.
    pub start: u32,
    /// One past the last byte of the region in the bundled text.
    pub end: u32,
    /// File the region's bytes were read from.
    pub origin: PathBuf,
    /// Byte offset of `start` within `origin`.
    pub origin_start: u32,
}

/// The `(start, end, file, project)` ranges of an assembled unit a
/// compile-time fold anchors each region's relative reads at, outermost
/// first. `project` is the directory holding the origin file's
/// `project.toml`, when it has one: the fold confines a region to the
/// project that owns it, so the packaging layer answers it once here
/// rather than letting the evaluator guess from the path.
#[must_use]
pub fn comptime_origins(spans: &[BundledSpan]) -> Vec<(u32, u32, String, Option<String>)> {
    let mut projects: std::collections::BTreeMap<PathBuf, Option<PathBuf>> =
        std::collections::BTreeMap::new();
    spans
        .iter()
        .map(|span| {
            let project = projects
                .entry(span.origin.clone())
                .or_insert_with(|| project_of(&span.origin));
            (
                span.start,
                span.end,
                span.origin.to_string_lossy().into_owned(),
                project
                    .as_ref()
                    .map(|dir| dir.to_string_lossy().into_owned()),
            )
        })
        .collect()
}

/// The directory holding `origin`'s project manifest, when it has one.
/// The wasm build has no manifest reader, so it anchors per file there.
#[cfg(not(target_arch = "wasm32"))]
fn project_of(origin: &Path) -> Option<PathBuf> {
    crate::manifest::find_manifest(origin)
        .and_then(|manifest| manifest.parent().map(Path::to_path_buf))
}

#[cfg(target_arch = "wasm32")]
fn project_of(_origin: &Path) -> Option<PathBuf> {
    None
}

/// `spans` as they lie in a unit a compile-time fold rewrote. `splices` are
/// the `(start, end, len)` stretches the fold replaced, in source order:
/// bytes `start..end` of the text before it became `len` bytes. Each range
/// moves by what the splices ahead of it added or removed, a range a splice
/// falls in is cut around it, and each splice's own text is attributed to
/// `generated`, after every other range so it outranks the ones around it.
#[must_use]
pub fn spliced_spans(
    spans: &[BundledSpan],
    splices: &[(u32, u32, u32)],
    generated: &Path,
) -> Vec<BundledSpan> {
    // Where `offset`, a position no splice replaced, lies after the fold.
    let moved = |offset: u32| -> u32 {
        let delta: i64 = splices
            .iter()
            .filter(|&&(_, end, _)| end <= offset)
            .map(|&(start, end, len)| i64::from(len) - i64::from(end - start))
            .sum();
        u32::try_from(i64::from(offset) + delta).unwrap_or(u32::MAX)
    };
    let mut out = Vec::with_capacity(spans.len() + splices.len());
    for span in spans {
        let mut from = span.start;
        let mut keep = |start: u32, end: u32| {
            if start < end {
                out.push(BundledSpan {
                    start: moved(start),
                    end: moved(end),
                    origin: span.origin.clone(),
                    origin_start: span.origin_start + (start - span.start),
                });
            }
        };
        for &(start, end, _) in splices {
            if start < span.end && end > span.start {
                keep(from, start.max(from));
                from = from.max(end);
            }
        }
        keep(from, span.end);
    }
    for &(start, _, len) in splices {
        if len > 0 {
            let at = moved(start);
            out.push(BundledSpan {
                start: at,
                end: at + len,
                origin: generated.to_path_buf(),
                origin_start: 0,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start: u32, end: u32, origin: &str, origin_start: u32) -> BundledSpan {
        BundledSpan {
            start,
            end,
            origin: PathBuf::from(origin),
            origin_start,
        }
    }

    #[test]
    fn a_splice_moves_the_ranges_after_it_and_cuts_the_range_it_falls_in() {
        // `a.gos` is bytes 0..100 and `b.gos` bytes 100..200; a fold turned
        // bytes 10..30 of `a.gos` into 5 bytes.
        let spans = [span(0, 200, "a.gos", 0), span(100, 200, "b.gos", 0)];
        let got = spliced_spans(&spans, &[(10, 30, 5)], Path::new("<generated>"));
        assert_eq!(
            got,
            vec![
                span(0, 10, "a.gos", 0),
                span(15, 185, "a.gos", 30),
                span(85, 185, "b.gos", 0),
                span(10, 15, "<generated>", 0),
            ]
        );
    }

    #[test]
    fn no_splices_leave_the_ranges_as_they_are() {
        let spans = [span(0, 50, "a.gos", 0), span(20, 40, "b.gos", 3)];
        assert_eq!(
            spliced_spans(&spans, &[], Path::new("<generated>")),
            spans.to_vec()
        );
    }
}
