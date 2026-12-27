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

/// Splits a request path into decoded segments, once per request.
/// Segments are compared and captured decoded, as Go's `ServeMux` does:
/// percent-encoding is how a URL carries a value, not part of the value.
/// The path is split before decoding, so an encoded `/` stays inside its
/// segment.
#[must_use]
pub fn split_path(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| crate::codec::percent::decode(s, crate::codec::percent::Component::Path))
        .collect()
}

/// Match decoded `path_segs` against a parsed route pattern, collecting
/// `{name}` captures. Returns `Some(params)` on a match (params empty
/// when the pattern is fully literal), `None` when it does not match.
pub fn route_segments_match(
    segments: &[RouteSegment],
    path_segs: &[String],
) -> Option<Vec<(String, String)>> {
    let mut params: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    let mut j = 0;
    while i < segments.len() {
        match &segments[i] {
            RouteSegment::CaptureAll(name) => {
                params.push((name.clone(), path_segs[j..].join("/")));
                return Some(params);
            }
            RouteSegment::Capture(name) => {
                if j >= path_segs.len() {
                    return None;
                }
                params.push((name.clone(), path_segs[j].clone()));
                i += 1;
                j += 1;
            }
            RouteSegment::Literal(lit) => {
                if j >= path_segs.len() || path_segs[j] != *lit {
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
    fn split_path_decodes_and_drops_empty_segments() {
        assert_eq!(
            split_path("/a%20b//c/"),
            vec!["a b".to_string(), "c".to_string()]
        );
        assert_eq!(split_path("/"), Vec::<String>::new());
        assert_eq!(split_path(""), Vec::<String>::new());
        assert_eq!(
            split_path("/x%2Fy/z"),
            vec!["x/y".to_string(), "z".to_string()]
        );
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
            let bucketed = index
                .candidates(segs.first().map(String::as_str))
                .into_iter()
                .find(|&i| route_segments_match(&compiled[i as usize], &segs).is_some());
            assert_eq!(bucketed, linear.map(|i| i as u32), "path {path}");
        }
    }
}
