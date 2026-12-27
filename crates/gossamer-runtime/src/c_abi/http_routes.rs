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

/// Dispatch index over a route table, maintained at registration
/// past `ROUTE_INDEX_THRESHOLD` routes: a segment tree with one
/// segment per edge. Each node looks its literal children up in a
/// hash map; one capture child handles captures and the node keeps
/// the routes that end there and the rest routes that cover the
/// remainder. Lookup decodes each path segment once per node,
/// follows the literal and capture children, and returns the
/// candidates in registration order, so the first match is the same
/// route the linear scan would pick.
#[derive(Clone, Default)]
pub struct RouteIndex {
    /// Tree nodes; node 0 is the root.
    nodes: Vec<Node>,
}

/// One node of the segment tree: literal children by segment, one
/// capture child, the routes ending here and the rest routes whose
/// capture starts here.
#[derive(Clone, Default)]
struct Node {
    /// Literal segment -> child node.
    literal: HashMap<String, u32>,
    /// Child reached by any single capture segment.
    capture: Option<u32>,
    /// Routes ending exactly at this node.
    terminal: Vec<u32>,
    /// Routes whose next segment is a rest capture at this node:
    /// they match any remainder, including empty.
    rest: Vec<u32>,
}

/// Inserts one compiled pattern into the arena. Literal segments
/// descend (or create) the hash-map child; captures descend the
/// shared capture child; a rest capture adds the route to the
/// node's rest list and ends the insertion.
fn insert_node(nodes: &mut Vec<Node>, segments: &[RouteSegment], idx: u32) {
    if nodes.is_empty() {
        nodes.push(Node::default());
    }
    let mut node = 0usize;
    for segment in segments {
        match segment {
            RouteSegment::Literal(lit) => {
                let existing = nodes[node].literal.get(lit).copied();
                if let Some(child) = existing {
                    node = child as usize;
                } else {
                    nodes.push(Node::default());
                    let child = (nodes.len() - 1) as u32;
                    nodes[node].literal.insert(lit.clone(), child);
                    node = child as usize;
                }
            }
            RouteSegment::Capture(_) => {
                if let Some(child) = nodes[node].capture {
                    node = child as usize;
                } else {
                    nodes.push(Node::default());
                    let child = (nodes.len() - 1) as u32;
                    nodes[node].capture = Some(child);
                    node = child as usize;
                }
            }
            RouteSegment::CaptureAll(_) => {
                nodes[node].rest.push(idx);
                return;
            }
        }
    }
    nodes[node].terminal.push(idx);
}

/// Collects every route index the tree can reach for the raw
/// `path_segs`, descending literal and capture children; rest routes
/// match at any visited node. Candidates are confirmed by
/// `route_segments_match`.
fn collect_candidates(nodes: &[Node], path_segs: &[&str], out: &mut Vec<u32>) {
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    while let Some((node_idx, depth)) = stack.pop() {
        let node = &nodes[node_idx];
        out.extend(node.rest.iter().copied());
        if depth == path_segs.len() {
            out.extend(node.terminal.iter().copied());
            continue;
        }
        let segment = decode_segment(path_segs[depth]);
        if let Some(child) = node.literal.get(segment.as_ref()) {
            stack.push((*child as usize, depth + 1));
        }
        if let Some(child) = node.capture {
            stack.push((child as usize, depth + 1));
        }
    }
}

impl RouteIndex {
    /// An empty index; routes are added with `push`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds an index over every route's compiled segments,
    /// in registration order.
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
        insert_node(&mut self.nodes, segments, idx);
    }

    /// Candidate route indices for the raw `path_segs`, ascending
    /// registration order. Every route that could match is included.
    #[must_use]
    pub fn candidates(&self, path_segs: &[&str]) -> Vec<u32> {
        let mut out: Vec<u32> = Vec::new();
        if !self.nodes.is_empty() {
            collect_candidates(&self.nodes, path_segs, &mut out);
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

    /// Pattern literals are compared in decoded form: the raw pattern
    /// text "a%20b" does not match the decoded segment.
    #[test]
    fn literals_compare_decoded_and_captures_decode() {
        let segs = parse_route_pattern("/a b/{id}");
        let hit = route_segments_match(&segs, &split_path("/a%20b/x%2Fy"));
        assert_eq!(hit, Some(vec![("id".to_string(), "x/y".to_string())]));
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

    /// The index must return exactly the routes a plain scan matches,
    /// in registration order, so first-match selection (and moving on
    /// to the next match when a method differs) is unchanged.
    #[test]
    fn trie_candidates_match_a_plain_scan() {
        let mut patterns: Vec<String> = vec![
            "/".to_string(),
            "/health".to_string(),
            "/users/{id}".to_string(),
            "/users/me".to_string(),
            "/files/{path...}".to_string(),
            "/{locale}".to_string(),
            "/{locale}/about".to_string(),
            "/{a}/x/{b}".to_string(),
            "/{lang}/{rest...}".to_string(),
        ];
        for i in 0..80 {
            patterns.push(format!("/r{i}/x"));
            patterns.push(format!("/u{i}/{{id}}"));
        }
        for i in 0..80 {
            patterns.push(format!("/api/v1/r{i}"));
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
            "/api/v1/r42",
            "/api/v1/missing",
            "/nope/deep/path",
            "/en/x/deep",
            "/en/some/deep/path",
        ] {
            let segs = split_path(path);
            let mut expected: Vec<u32> = Vec::new();
            for (i, pattern) in compiled.iter().enumerate() {
                if route_segments_match(pattern, &segs).is_some() {
                    expected.push(i as u32);
                }
            }
            let got: Vec<u32> = index
                .candidates(&segs)
                .into_iter()
                .filter(|&i| route_segments_match(&compiled[i as usize], &segs).is_some())
                .collect();
            assert_eq!(got, expected, "path {path}");
        }
    }

    /// A large table of shared-prefix routes, capture-first twins and
    /// literals: candidates match the plain scan on every path.
    #[test]
    fn trie_candidates_match_a_plain_scan_on_a_large_table() {
        let mut patterns: Vec<String> = Vec::new();
        for i in 0..600 {
            patterns.push(format!("/{{c{i}}}/x"));
        }
        for i in 0..500 {
            patterns.push(format!("/api/v1/resource{i}/item"));
        }
        patterns.push("/health".to_string());
        patterns.push("/users/{id}".to_string());
        patterns.push("/a b/{id}".to_string());
        patterns.push("/files/{path...}".to_string());
        patterns.push("/".to_string());
        patterns.push("/{a}/x/{b}".to_string());
        patterns.push("/{lang}/{rest...}".to_string());
        let compiled: Vec<Vec<RouteSegment>> =
            patterns.iter().map(|p| parse_route_pattern(p)).collect();
        let index = RouteIndex::build(compiled.iter().map(Vec::as_slice));
        for path in [
            "/health",
            "/api/v1/resource42/item",
            "/users/abc",
            "/a%20b/xyz",
            "/files/a/b.txt",
            "/",
            "/en/x",
            "/r42/x",
            "/nope/deep/path",
        ] {
            let segs = split_path(path);
            let mut expected: Vec<u32> = Vec::new();
            for (i, pattern) in compiled.iter().enumerate() {
                if route_segments_match(pattern, &segs).is_some() {
                    expected.push(i as u32);
                }
            }
            let got: Vec<u32> = index
                .candidates(&segs)
                .into_iter()
                .filter(|&i| route_segments_match(&compiled[i as usize], &segs).is_some())
                .collect();
            assert_eq!(got, expected, "path {path}");
        }
        let segs = split_path("/health");
        assert!(index.candidates(&segs).contains(&1100));
    }
}
