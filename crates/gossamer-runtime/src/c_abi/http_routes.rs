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
/// past `ROUTE_INDEX_THRESHOLD` routes. Literal-first routes are
/// keyed by first segment in a hash bucket (one lookup per request,
/// independent of table size); capture-first, rest-first and root
/// routes live in a segment radix arena whose shared capture edge
/// keeps their candidate set proportional to the path, not to their
/// count. Selection stays first-match by registration order:
/// candidates arrive lowest index first and the walker takes the
/// first that matches.
#[derive(Clone, Default)]
pub struct RouteIndex {
    /// Literal first segment -> route indices, registration order.
    by_first: HashMap<String, Vec<u32>>,
    /// Radix arena for routes without a literal first segment;
    /// node 0 is the root.
    capture_arena: Vec<RadixNode>,
}

/// One node of the segment radix tree. Literal edges carry
/// compressed segment runs, so nodes exist only where patterns
/// diverge or end; the capture edge consumes one segment and
/// rest routes terminate at the node they diverge from.
#[derive(Clone, Default)]
pub struct RadixNode {
    /// Compressed literal edges: (segment run, child node). First
    /// segments are distinct among siblings.
    literal_edges: Vec<(Vec<String>, u32)>,
    /// Child reached by any single capture segment.
    capture: Option<u32>,
    /// Routes ending exactly at this node.
    terminal: Vec<u32>,
    /// Routes whose next segment is a rest capture at this node:
    /// they match any remainder, including empty.
    rest: Vec<u32>,
}

/// Appends a fresh node to the arena and returns its index.
fn push_radix_node(nodes: &mut Vec<RadixNode>) -> usize {
    nodes.push(RadixNode::default());
    nodes.len() - 1
}

/// Length of the shared segment prefix of `left` and `right`.
fn common_prefix_len(left: &[String], right: &[String]) -> usize {
    let mut matched = 0;
    while matched < left.len() && matched < right.len() && left[matched] == right[matched] {
        matched += 1;
    }
    matched
}

/// Inserts one compiled pattern into the radix arena. Literal runs
/// become (or split) compressed edges; captures descend the shared
/// capture edge; rest captures terminate the insertion at the node.
/// A literal run is maximal (only literals) by construction, and a
/// split edge's shared prefix length is positive because edges are
/// only found by a matching first segment.
fn radix_insert(nodes: &mut Vec<RadixNode>, segments: &[RouteSegment], idx: u32) {
    if nodes.is_empty() {
        nodes.push(RadixNode::default());
    }
    let mut node = 0usize;
    let mut i = 0usize;
    loop {
        if i == segments.len() {
            nodes[node].terminal.push(idx);
            return;
        }
        match &segments[i] {
            RouteSegment::CaptureAll(_) => {
                nodes[node].rest.push(idx);
                return;
            }
            RouteSegment::Capture(_) => {
                if let Some(child) = nodes[node].capture {
                    node = child as usize;
                } else {
                    let child = push_radix_node(nodes);
                    nodes[node].capture = Some(child as u32);
                    node = child;
                }
                i += 1;
            }
            RouteSegment::Literal(first) => {
                let mut run: Vec<String> = Vec::new();
                let mut j = i;
                while j < segments.len() {
                    match &segments[j] {
                        RouteSegment::Literal(lit) => {
                            run.push(lit.clone());
                            j += 1;
                        }
                        _ => break,
                    }
                }
                let edge_pos = nodes[node]
                    .literal_edges
                    .iter()
                    .position(|(segs, _)| segs.first() == Some(first));
                match edge_pos {
                    None => {
                        let child = push_radix_node(nodes);
                        nodes[node].literal_edges.push((run, child as u32));
                        node = child;
                        i = j;
                    }
                    Some(pos) => {
                        let common = common_prefix_len(&nodes[node].literal_edges[pos].0, &run);
                        if common == nodes[node].literal_edges[pos].0.len() {
                            let child = nodes[node].literal_edges[pos].1 as usize;
                            node = child;
                            i += common;
                        } else {
                            let old_child = nodes[node].literal_edges[pos].1;
                            let old_segs = nodes[node].literal_edges[pos].0.clone();
                            let mid = push_radix_node(nodes);
                            nodes[node].literal_edges[pos].0 = old_segs[..common].to_vec();
                            nodes[node].literal_edges[pos].1 = mid as u32;
                            nodes[mid]
                                .literal_edges
                                .push((old_segs[common..].to_vec(), old_child));
                            if common == run.len() {
                                node = mid;
                                i += common;
                            } else {
                                let leaf = push_radix_node(nodes);
                                nodes[mid]
                                    .literal_edges
                                    .push((run[common..].to_vec(), leaf as u32));
                                node = leaf;
                                i = j;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Collect every route index the radix tree can reach for the raw
/// `path_segs`: matching literal edges (compared decoded) and the
/// capture edge descend, rest routes at any visited node match the
/// remainder. Candidates are confirmed by `route_segments_match`.
fn radix_candidates(nodes: &[RadixNode], path_segs: &[&str], out: &mut Vec<u32>) {
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    while let Some((node_idx, depth)) = stack.pop() {
        let node = &nodes[node_idx];
        out.extend(node.rest.iter().copied());
        if depth == path_segs.len() {
            out.extend(node.terminal.iter().copied());
            continue;
        }
        for (segs, child) in &node.literal_edges {
            if segs.len() <= path_segs.len() - depth
                && segs
                    .iter()
                    .zip(&path_segs[depth..])
                    .all(|(lit, raw)| decode_segment(raw).as_ref() == lit.as_str())
            {
                stack.push((*child as usize, depth + segs.len()));
            }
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
        Self {
            by_first: HashMap::new(),
            capture_arena: Vec::new(),
        }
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
        match segments.first() {
            Some(RouteSegment::Literal(lit)) => {
                self.by_first.entry(lit.clone()).or_default().push(idx);
            }
            _ => radix_insert(&mut self.capture_arena, segments, idx),
        }
    }

    /// Candidate route indices for the raw `path_segs`, ascending
    /// registration order. Every route that could match is included.
    #[must_use]
    pub fn candidates(&self, path_segs: &[&str]) -> Vec<u32> {
        let mut out: Vec<u32> = Vec::new();
        if let Some(first) = path_segs.first() {
            let decoded = decode_segment(first);
            if let Some(idxs) = self.by_first.get(decoded.as_ref()) {
                out.extend(idxs.iter().copied());
            }
        }
        if !self.capture_arena.is_empty() {
            radix_candidates(&self.capture_arena, path_segs, &mut out);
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
            "/en/x/deep",
            "/en/some/deep/path",
            "/en",
        ] {
            let segs = split_path(path);
            let linear = compiled
                .iter()
                .position(|pattern| route_segments_match(pattern, &segs).is_some());
            let bucketed = index
                .candidates(&segs)
                .into_iter()
                .find(|&i| route_segments_match(&compiled[i as usize], &segs).is_some());
            assert_eq!(bucketed, linear.map(|i| i as u32), "path {path}");
        }
    }
    #[test]
    fn hybrid_candidates_select_the_same_first_match() {
        let mut patterns: Vec<String> = Vec::new();
        for i in 0..600 {
            patterns.push(format!("/{{c{i}}}/x"));
        }
        for i in 0..500 {
            patterns.push(format!("/r{i}/x"));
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
            "/users/abc",
            "/a%20b/xyz",
            "/files/a/b.txt",
            "/",
            "/en/x",
            "/r42/x",
            "/nope/deep/path",
        ] {
            let segs = split_path(path);
            let linear = compiled
                .iter()
                .position(|pattern| route_segments_match(pattern, &segs).is_some());
            let radix = index
                .candidates(&segs)
                .into_iter()
                .find(|&i| route_segments_match(&compiled[i as usize], &segs).is_some());
            assert_eq!(radix, linear.map(|i| i as u32), "path {path}");
        }
        let segs = split_path("/health");
        assert!(index.candidates(&segs).contains(&1100));
    }
}
