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
    let mut rest = query.as_bytes();
    let mut start = 0;
    while start <= query.len() {
        let len = memchr::memchr(b'&', rest).unwrap_or(rest.len());
        let pair = &query[start..start + len];
        if !pair.is_empty() {
            let (name, value) = match memchr::memchr(b'=', pair.as_bytes()) {
                Some(at) => (&pair[..at], &pair[at + 1..]),
                None => (pair, ""),
            };
            visit(&decoded_component(name), &decoded_component(value));
        }
        start += len + 1;
        rest = query.as_bytes().get(start..).unwrap_or_default();
    }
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
    use super::parse_query_pairs;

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
}
