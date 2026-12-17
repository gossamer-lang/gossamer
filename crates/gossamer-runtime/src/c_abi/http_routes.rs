pub(crate) enum RouteSegment {
    Literal(String),
    Capture(String),    // `{name}` - captures one path segment
    CaptureAll(String), // `{name...}` - captures the rest
}

/// The captures of `path` under the route `pattern`, `None` when it does not
/// match; the one matcher both tiers route with.
#[must_use]
pub fn route_captures(pattern: &str, path: &str) -> Option<Vec<(String, String)>> {
    route_segments_match(&parse_route_pattern(pattern), path)
}

pub(crate) fn parse_route_pattern(pattern: &str) -> Vec<RouteSegment> {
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

/// Match `path` against a parsed route pattern, collecting `{name}`
/// captures. Returns `Some(params)` on a match (params empty when the
/// pattern is fully literal), `None` when the route does not match.
///
/// Segments are compared and captured decoded, as Go's `ServeMux` does:
/// percent-encoding is how a URL carries a value, not part of the value.
/// The path is split before decoding, so an encoded `/` stays inside its
/// segment.
pub(crate) fn route_segments_match(
    segments: &[RouteSegment],
    path: &str,
) -> Option<Vec<(String, String)>> {
    let path_segs: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| crate::codec::percent::decode(s, crate::codec::percent::Component::Path))
        .collect();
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
