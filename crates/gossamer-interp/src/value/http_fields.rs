//! The fields of an `http::Request` or `http::Response` value that follow
//! other fields, kept the way the compiled tiers' runtime handles keep them:
//! `query_pairs` is the parsed `query`, a request's `body` the text of its
//! `raw_body`, a response's `body` the text of its `raw_bytes`, and its
//! `location` the `Location` header.

use std::sync::Arc;

use super::{SmolStr, Value};

/// Completes and reconciles the fields of an `http::Request` or
/// `http::Response` value named `name`: a field the value lacks takes what
/// the runtime would hold for it, and a field that follows another is
/// derived again from it. `changed` names the field an assignment just
/// wrote, which then decides a pair that disagrees; `None` builds the value.
pub(crate) fn settle(name: &str, fields: &mut Vec<(&'static str, Value)>, changed: Option<&str>) {
    match name {
        "http::Request" => {
            settle_request(fields, changed);
            in_layout_order(fields, &REQUEST_LAYOUT);
        }
        "http::Response" => {
            settle_response(fields, changed);
            in_layout_order(fields, &RESPONSE_LAYOUT);
        }
        _ => {}
    }
}

/// The field order of every `http::Request` value: the VM caches a field's
/// position per type, so two requests must never lay their fields out
/// differently, whichever fields a literal names.
const REQUEST_LAYOUT: [&str; 8] = [
    "method",
    "path",
    "query",
    "query_pairs",
    "headers",
    "body",
    "raw_body",
    "peer_addr",
];

/// The field order of every `http::Response` value: the VM caches a field's
/// position per type, so two responses must never lay their fields out
/// differently, whichever builder made them.
const RESPONSE_LAYOUT: [&str; 6] = [
    "status",
    "body",
    "content_type",
    "raw_bytes",
    "headers",
    "location",
];

/// Puts the fields `layout` names first, in its order, and keeps any other
/// field after them in the order it had.
fn in_layout_order(fields: &mut [(&'static str, Value)], layout: &[&str]) {
    let rank = |name: &str| {
        layout
            .iter()
            .position(|n| *n == name)
            .unwrap_or(layout.len())
    };
    fields.sort_by_key(|(name, _)| rank(name));
}

fn field<'a>(fields: &'a [(&'static str, Value)], name: &str) -> Option<&'a Value> {
    fields
        .iter()
        .find(|(n, v)| *n == name && !matches!(v, Value::Unit))
        .map(|(_, v)| v)
}

fn set(fields: &mut Vec<(&'static str, Value)>, name: &'static str, value: Value) {
    match fields.iter_mut().find(|(n, _)| *n == name) {
        Some(slot) => slot.1 = value,
        None => fields.push((name, value)),
    }
}

fn text(fields: &[(&'static str, Value)], name: &str) -> String {
    match field(fields, name) {
        Some(Value::String(s)) => s.as_str().to_string(),
        _ => String::new(),
    }
}

fn string(text: &str) -> Value {
    Value::String(SmolStr::from(text.to_string()))
}

fn pairs(fields: &[(&'static str, Value)], name: &str) -> Vec<(String, String)> {
    let Some(value) = field(fields, name) else {
        return Vec::new();
    };
    let Value::Array(items) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Value::Tuple(parts) => match (parts.first(), parts.get(1)) {
                (Some(Value::String(a)), Some(Value::String(b))) => {
                    Some((a.as_str().to_string(), b.as_str().to_string()))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn pair_values(pairs: &[(String, String)]) -> Value {
    Value::Array(Arc::new(
        pairs
            .iter()
            .map(|(a, b)| Value::Tuple(Arc::from(vec![string(a), string(b)])))
            .collect(),
    ))
}

fn byte_values(bytes: &[u8]) -> Value {
    Value::Array(Arc::new(
        bytes.iter().map(|b| Value::Int(i64::from(*b))).collect(),
    ))
}

fn bytes(fields: &[(&'static str, Value)], name: &str) -> Vec<u8> {
    match field(fields, name) {
        Some(Value::String(text)) => text.as_str().as_bytes().to_vec(),
        Some(other) => other.bytes_or_empty(),
        None => Vec::new(),
    }
}

/// The value `name` holds is one the settling must not replace: a field the
/// value was built with stays as it was built, whatever form it takes.
fn present(fields: &[(&'static str, Value)], name: &str) -> bool {
    field(fields, name).is_some()
}

fn settle_request(fields: &mut Vec<(&'static str, Value)>, changed: Option<&str>) {
    for name in ["method", "path", "query", "peer_addr"] {
        if !present(fields, name) {
            set(fields, name, string(""));
        }
    }
    if !present(fields, "headers") {
        set(fields, "headers", pair_values(&[]));
    }
    let query_from_pairs = match changed {
        Some(name) => name == "query_pairs",
        None => present(fields, "query_pairs") && text(fields, "query").is_empty(),
    };
    if query_from_pairs {
        let query =
            gossamer_runtime::c_abi::http_query::encode_query_pairs(&pairs(fields, "query_pairs"));
        set(fields, "query", string(&query));
    } else if changed == Some("query") || !present(fields, "query_pairs") {
        let parsed = gossamer_runtime::c_abi::http_query::parse_query_pairs(&text(fields, "query"));
        set(fields, "query_pairs", pair_values(&parsed));
    }
    let body_from_raw = match changed {
        Some(name) => name == "raw_body",
        // An empty `body` beside the bytes says nothing the bytes do not, as
        // an empty `query` beside `query_pairs` does.
        None => present(fields, "raw_body") && text(fields, "body").is_empty(),
    };
    if body_from_raw {
        let raw = bytes(fields, "raw_body");
        set(fields, "body", string(&String::from_utf8_lossy(&raw)));
    } else if changed == Some("body") || !present(fields, "raw_body") {
        if !present(fields, "body") {
            set(fields, "body", string(""));
        }
        let body = bytes(fields, "body");
        set(fields, "raw_body", byte_values(&body));
    }
}

fn settle_response(fields: &mut Vec<(&'static str, Value)>, changed: Option<&str>) {
    if !present(fields, "status") {
        set(fields, "status", Value::Int(200));
    }
    if !present(fields, "content_type") {
        set(fields, "content_type", string(""));
    }
    if changed == Some("raw_bytes") {
        let raw = bytes(fields, "raw_bytes");
        set(fields, "body", string(&String::from_utf8_lossy(&raw)));
    } else if changed == Some("body") || !present(fields, "raw_bytes") {
        if !present(fields, "body") {
            set(fields, "body", string(""));
        }
        let body = bytes(fields, "body");
        // A body given as bytes is read back as text, like any other.
        if !matches!(field(fields, "body"), Some(Value::String(_))) {
            set(fields, "body", string(&String::from_utf8_lossy(&body)));
        }
        set(fields, "raw_bytes", byte_values(&body));
    }
    let mut headers = pairs(fields, "headers");
    if changed == Some("location") {
        let location = text(fields, "location");
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("location"));
        headers.push(("location".to_string(), location));
        set(fields, "headers", pair_values(&headers));
        return;
    }
    if !present(fields, "headers") {
        set(fields, "headers", pair_values(&headers));
    }
    let from_headers = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("location"))
        .map(|(_, value)| value.clone());
    match from_headers {
        Some(location) if changed == Some("headers") || !present(fields, "location") => {
            set(fields, "location", string(&location));
        }
        None if changed == Some("headers") || !present(fields, "location") => {
            set(fields, "location", string(""));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::settle;
    use crate::value::Value;

    #[test]
    fn a_response_built_in_any_field_order_settles_into_one_layout() {
        let mut fields = vec![
            ("status", Value::Int(500)),
            ("body", Value::String("internal server error".into())),
            ("headers", Value::Array(std::sync::Arc::new(Vec::new()))),
            ("content_type", Value::String("text/plain".into())),
        ];
        settle("http::Response", &mut fields, None);
        let names: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "status",
                "body",
                "content_type",
                "raw_bytes",
                "headers",
                "location"
            ]
        );
    }
}
