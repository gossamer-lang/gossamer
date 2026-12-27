use std::borrow::Cow;
use std::collections::HashMap;

/// Above this many routes the walkers switch from a linear
/// first-match scan to the first-segment bucket index.
pub const ROUTE_INDEX_THRESHOLD: usize = 64;

/// One segment of a compiled route pattern.
#[derive(Clone)]
pub enum RouteSegment {
    /// Matches one identical path segment.
    Literal(String),
    /// `{name}` - captures one path segment.
    Capture(String),
    /// `{name...}` - captures the rest of the path.
    CaptureAll(String),
}

/// The captures of `path` under the route `pattern`, `None` when it does not
/// match; the one matcher both tiers route with.
#[must_use]
pub fn route_captures(pattern: &str, path: &str) -> Option<Vec<(String, String)>> {
    route_segments_match(&parse_route_pattern(pattern), &split_path(path))
}

/// Compiles a route pattern into segments. Parsing happens once, at
/// registration; dispatch never re-parses.
#[must_use]
pub fn parse_route_pattern(pattern: &str) -> Vec<RouteSegment> {
    let mut out = Vec::new();
    for seg in pattern.split('/').filter(|s| !s.is_empty()) {
        if seg.starts_with('{') && seg.ends_with("...}") {
            out.push(RouteSegment::CaptureAll(seg[1..seg.len() - 4].to_string()));
        } else if seg.starts_with('{') && seg.ends_with('}') {
            out.push(RouteSegment::Capture(seg[1..seg.len() - 1].to_string()));
        } else {
            out.push(RouteSegment::Literal(seg.to_string()));
        }
    }
    out
}

/// Percent-decodes one raw path segment, borrowing the text when
/// it carries no escape.
#[must_use]
pub fn decode_segment(raw: &str) -> Cow<'_, str> {
    crate::codec::percent::decode_path_cow(raw)
}

/// Splits a request path into raw segments, once per request.
/// Segments stay borrowed slices of `path`; decoding happens lazily
/// in the matcher (literal compares and captures), so an unescaped
/// path allocates only the slice list. Percent-encoding is how a URL
/// carries a value, not part of the value: decoding before capture
/// keeps an encoded `/` inside its segment.
#[must_use]
pub fn split_path(path: &str) -> Vec<&str> {
    let mut out = Vec::with_capacity(path.bytes().filter(|b| *b == b'/').count() + 1);
    out.extend(path.split('/').filter(|s| !s.is_empty()));
    out
}

/// Match raw `path_segs` (from `split_path`) against a parsed route
/// pattern, collecting `{name}` captures decoded. Returns
/// `Some(params)` on a match (params empty when the pattern is fully
/// literal), `None` when it does not match. Literal segments compare
/// in decoded form, as Go's `ServeMux` does.
pub fn route_segments_match(
    segments: &[RouteSegment],
    path_segs: &[&str],
) -> Option<Vec<(String, String)>> {
    let mut params: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    let mut j = 0;
    while i < segments.len() {
        match &segments[i] {
            RouteSegment::CaptureAll(name) => {
                let rest: Vec<Cow<str>> =
                    path_segs[j..].iter().map(|s| decode_segment(s)).collect();
                params.push((name.clone(), rest.join("/")));
                return Some(params);
            }
            RouteSegment::Capture(name) => {
                if j >= path_segs.len() {
                    return None;
                }
                params.push((name.clone(), decode_segment(path_segs[j]).into_owned()));
                i += 1;
                j += 1;
            }
            RouteSegment::Literal(lit) => {
                if j >= path_segs.len() || decode_segment(path_segs[j]).as_ref() != lit.as_str() {
                    return None;
                }
                i += 1;
                j += 1;
            }
        }
    }
    if j == path_segs.len() {
        Some(params)
    } else {
        None
    }
}

/// First-segment bucket index over a route table. A route whose first
/// segment is a literal lives in that segment's bucket; capture-first,
/// rest-first and root routes are candidates for every path. Selection
/// stays first-match by registration order: candidates arrive lowest
/// index first and the walker takes the first that matches.
#[derive(Clone, Default)]
pub struct RouteIndex {
    /// Literal first segment -> route indices, registration order.
    by_first: HashMap<String, Vec<u32>>,
    /// Routes with no literal first segment: candidates for any path.
    always: Vec<u32>,
}

impl RouteIndex {
    /// An empty index; routes are added with `push`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds an index over every route's compiled segments, in
    /// registration order.
    #[must_use]
    pub fn build<'a>(segments: impl Iterator<Item = &'a [RouteSegment]>) -> Self {
        let mut index = Self::new();
        for (i, segs) in segments.enumerate() {
            index.push(i as u32, segs);
        }
        index
    }

    /// Adds one route at registration index `idx`.
    pub fn push(&mut self, idx: u32, segments: &[RouteSegment]) {
        match segments.first() {
            Some(RouteSegment::Literal(lit)) => {
                self.by_first.entry(lit.clone()).or_default().push(idx);
            }
            _ => self.always.push(idx),
        }
    }

    /// Candidate route indices for a path whose first decoded segment
    /// is `first` (`None` for the root path), ascending registration
    /// order. Every route that could match the path is included.
    #[must_use]
    pub fn candidates(&self, first: Option<&str>) -> Vec<u32> {
        let mut out: Vec<u32> = self.always.clone();
        if let Some(f) = first {
            if let Some(idxs) = self.by_first.get(f) {
                out.extend(idxs.iter().copied());
            }
        }
        out.sort_unstable();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_path_borrows_raw_segments() {
        assert_eq!(split_path("/a%20b//c/"), vec!["a%20b", "c"]);
        assert!(split_path("/").is_empty());
        assert!(split_path("").is_empty());
        assert_eq!(split_path("/x%2Fy/z"), vec!["x%2Fy", "z"]);
    }

    #[test]
    fn literals_compare_decoded_and_captures_decode() {
        let segs = parse_route_pattern("/a b/{id}");
        let hit = route_segments_match(&segs, &split_path("/a%20b/x%2Fy"));
        assert_eq!(hit, Some(vec![("id".to_string(), "x/y".to_string())]));
        // A pattern literal is compared in decoded form: the raw
        // pattern text "a%20b" does not match the decoded segment.
        let raw = parse_route_pattern("/a%20b");
        assert_eq!(route_segments_match(&raw, &split_path("/a%20b")), None);
    }

    #[test]
    fn segments_match_captures_and_rest() {
        let segs = parse_route_pattern("/users/{id}/files/{path...}");
        let hit = route_segments_match(&segs, &split_path("/users/42/files/a/b.txt"));
        assert_eq!(
            hit,
            Some(vec![
                ("id".to_string(), "42".to_string()),
                ("path".to_string(), "a/b.txt".to_string()),
            ])
        );
        assert_eq!(route_segments_match(&segs, &split_path("/users/42")), None);
        let root = parse_route_pattern("/");
        assert_eq!(route_segments_match(&root, &split_path("/")), Some(vec![]));
        assert_eq!(route_segments_match(&root, &split_path("/x")), None);
    }

    #[test]
    fn bucket_candidates_select_the_same_first_match() {
        let mut patterns: Vec<String> = vec![
            "/".to_string(),
            "/health".to_string(),
            "/users/{id}".to_string(),
            "/users/me".to_string(),
            "/files/{path...}".to_string(),
            "/{locale}".to_string(),
            "/{locale}/about".to_string(),
        ];
        for i in 0..80 {
            patterns.push(format!("/r{i}/x"));
            patterns.push(format!("/u{i}/{{id}}"));
        }
        patterns.push("/r42/x".to_string());
        let compiled: Vec<Vec<RouteSegment>> =
            patterns.iter().map(|p| parse_route_pattern(p)).collect();
        let index = RouteIndex::build(compiled.iter().map(Vec::as_slice));
        for path in [
            "/",
            "/health",
            "/users/42",
            "/users/me",
            "/files/a/b",
            "/en",
            "/en/about",
            "/r42/x",
            "/r7/x",
            "/u9/abc",
            "/nope/deep/path",
        ] {
            let segs = split_path(path);
            let linear = compiled
                .iter()
                .position(|pattern| route_segments_match(pattern, &segs).is_some());
            let first = segs.first().map(|s| decode_segment(s));
            let bucketed = index
                .candidates(first.as_deref())
                .into_iter()
                .find(|&i| route_segments_match(&compiled[i as usize], &segs).is_some());
            assert_eq!(bucketed, linear.map(|i| i as u32), "path {path}");
        }
    }
}
