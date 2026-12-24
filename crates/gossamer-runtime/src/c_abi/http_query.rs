//! Query-string parsing.
//!
//! Pure text handling with no platform surface, so it is available on every
//! target the runtime builds for - the parser a `query_pairs` answer comes
//! from must not differ between a native tier and a wasm one.

/// `name=value` pairs of a query string, percent-decoded, with `+`
/// read as a space. A pair with no `=` is the name alone.
///
/// The one implementation the bytecode VM, both compiled tiers, and the
/// Rust-side `http::Request` accessor all read `query_pairs` through:
/// three copies of this had drifted into two different answers for
/// `b=hello+world`.
#[must_use]
pub fn parse_query_pairs(query: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for_each_query_pair(query, |name, value| {
        out.push((name.to_string(), value.to_string()));
    });
    out
}

/// Calls `visit` with each decoded pair of `query`, in order.
pub(crate) fn for_each_query_pair(query: &str, mut visit: impl FnMut(&str, &str)) {
    let _ = find_query_pair(query, |name, value| {
        visit(name, value);
        None::<()>
    });
}

/// The first decoded value whose decoded name is `name` in `query`, or `None`
/// when no pair has it. A bare name answers the empty string.
#[must_use]
pub fn query_value(query: &str, name: &str) -> Option<String> {
    with_query_value(query, name, str::to_string)
}

/// `read` of the first decoded value whose decoded name is `name` in `query`,
/// or `None` when no pair has it. The value is borrowed from `query` unless it
/// holds an escape.
pub fn with_query_value<T>(query: &str, name: &str, read: impl FnOnce(&str) -> T) -> Option<T> {
    let mut read = Some(read);
    find_query_pair(query, |key, value| {
        if key == name {
            read.take().map(|read| read(value))
        } else {
            None
        }
    })
}

/// A bit for each byte with a meaning of its own in a query, all of which sort
/// below 64.
const SEPARATORS: u64 = (1 << b'&') | (1 << b'=') | (1 << b'+') | (1 << b'%');

/// Calls `visit` with each decoded pair of `query`, in order, until it answers
/// `Some`, and answers that.
fn find_query_pair<T>(query: &str, mut visit: impl FnMut(&str, &str) -> Option<T>) -> Option<T> {
    // One pass finds each pair's bounds, its first `=`, and whether it holds
    // an escape, so a plain pair is handed out without a second scan.
    let mut start = 0;
    let mut equals = None;
    let mut escaped = false;
    let mut emit = |start: usize, end: usize, equals: Option<usize>, escaped: bool| {
        if end == start {
            return None;
        }
        let (name, value) = match equals {
            Some(at) => (&query[start..at], &query[at + 1..end]),
            None => (&query[start..end], ""),
        };
        if escaped {
            visit(&decoded_component(name), &decoded_component(value))
        } else {
            visit(name, value)
        }
    };
    for (at, byte) in query.bytes().enumerate() {
        // Most bytes are letters and digits, which one test passes over.
        if byte > b'=' || (SEPARATORS >> byte) & 1 == 0 {
            continue;
        }
        if byte == b'=' {
            equals = equals.or(Some(at));
        } else if byte == b'&' {
            if let Some(found) = emit(start, at, equals, escaped) {
                return Some(found);
            }
            start = at + 1;
            equals = None;
            escaped = false;
        } else {
            escaped = true;
        }
    }
    emit(start, query.len(), equals, escaped)
}

/// The query string `pairs` spell, each name and value percent-encoded with
/// a space written as `+`: the text [`parse_query_pairs`] reads back as
/// `pairs`.
#[must_use]
pub fn encode_query_pairs(pairs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (i, (name, value)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        encode_query_component(name, &mut out);
        out.push('=');
        encode_query_component(value, &mut out);
    }
    out
}

/// Appends `text` to `out` with every byte outside the unreserved set
/// percent-encoded and a space written as `+`.
fn encode_query_component(text: &str, out: &mut String) {
    use std::fmt::Write as _;
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
}

/// One percent-decoded query component. An escape that is not two hex
/// digits is left as written, which is what a browser does with it.
#[must_use]
pub fn decode_query_component(text: &str) -> String {
    decoded_component(text).into_owned()
}

/// [`decode_query_component`] without a copy when there is nothing to decode.
fn decoded_component(text: &str) -> std::borrow::Cow<'_, str> {
    let bytes = text.as_bytes();
    if !bytes.iter().any(|b| matches!(b, b'+' | b'%')) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    out.push(byte);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    std::borrow::Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::{parse_query_pairs, query_value, with_query_value};

    fn pairs(query: &str) -> Vec<(String, String)> {
        parse_query_pairs(query)
    }

    fn pair(name: &str, value: &str) -> (String, String) {
        (name.to_string(), value.to_string())
    }

    #[test]
    fn query_pairs_keep_order_and_skip_empty_parts() {
        assert_eq!(pairs(""), []);
        assert_eq!(pairs("&&"), []);
        assert_eq!(pairs("a=1&&b=2&"), [pair("a", "1"), pair("b", "2")]);
        assert_eq!(pairs("flag&x=a=b"), [pair("flag", ""), pair("x", "a=b")]);
        assert_eq!(pairs("=v&k="), [pair("", "v"), pair("k", "")]);
    }

    #[test]
    fn query_pairs_are_decoded() {
        assert_eq!(
            pairs("q=hello+world&n%20m=%C3%A9&bad=%zz"),
            [
                pair("q", "hello world"),
                pair("n m", "\u{e9}"),
                pair("bad", "%zz")
            ]
        );
    }

    #[test]
    fn a_query_value_is_read_from_the_first_pair_with_the_name() {
        assert_eq!(query_value("a=1&b=2&a=3", "a").as_deref(), Some("1"));
        assert_eq!(query_value("a=1&b=2", "c"), None);
        assert_eq!(query_value("flag&b=2", "flag").as_deref(), Some(""));
        assert_eq!(
            query_value("name=hello+world%21", "name").as_deref(),
            Some("hello world!")
        );
        assert_eq!(query_value("na%6De=x", "name").as_deref(), Some("x"));
    }

    #[test]
    fn with_query_value_reads_the_value_once_and_only_on_a_match() {
        let mut reads = 0;
        let len = with_query_value("a=1&b=22&b=3", "b", |value| {
            reads += 1;
            value.len()
        });
        assert_eq!((len, reads), (Some(2), 1));
        assert_eq!(with_query_value("a=1", "b", |_| unreachable!()), None::<()>);
    }
}
