//! HTTP/1.1 chunked transfer coding (RFC 9112 section 7.1), one whole body at
//! a time.

/// `payload` framed as a chunked body: one data chunk holding it, then the
/// last chunk. An empty payload is the last chunk alone, since a chunk of
/// size zero is what ends the body.
#[must_use]
pub fn encode(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 24);
    if !payload.is_empty() {
        out.extend_from_slice(format!("{:x}\r\n", payload.len()).as_bytes());
        out.extend_from_slice(payload);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

/// The data of the complete chunked body `body`, its chunks concatenated;
/// chunk extensions and trailers are skipped. `None` when a size line is not
/// hexadecimal, a chunk runs past the end, a chunk's data is not followed by
/// CRLF, or the last chunk never comes.
#[must_use]
pub fn decode(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len());
    let mut at = 0;
    loop {
        let line_end = at + find_crlf(&body[at..])?;
        let line = std::str::from_utf8(&body[at..line_end]).ok()?;
        let size_text = line.split(';').next().unwrap_or(line).trim();
        let size = usize::from_str_radix(size_text, 16).ok()?;
        at = line_end + 2;
        if size == 0 {
            // Trailer fields, each ending in CRLF, then the empty line.
            loop {
                let end = at + find_crlf(&body[at..])?;
                if end == at {
                    return Some(out);
                }
                at = end + 2;
            }
        }
        let data_end = at.checked_add(size).filter(|end| *end <= body.len())?;
        out.extend_from_slice(&body[at..data_end]);
        if body.get(data_end..data_end + 2) != Some(b"\r\n".as_slice()) {
            return None;
        }
        at = data_end + 2;
    }
}

fn find_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|pair| pair == b"\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_body_is_the_last_chunk_alone() {
        assert_eq!(encode(b""), b"0\r\n\r\n");
        assert_eq!(decode(b"0\r\n\r\n").as_deref(), Some(&b""[..]));
    }

    #[test]
    fn a_body_round_trips_through_one_chunk() {
        let framed = encode(b"hello");
        assert_eq!(framed, b"5\r\nhello\r\n0\r\n\r\n");
        assert_eq!(decode(&framed).as_deref(), Some(&b"hello"[..]));
    }

    #[test]
    fn several_chunks_extensions_and_trailers_decode() {
        let wire = b"5;name=v\r\nhello\r\n7\r\n, world\r\n0\r\nExpires: never\r\n\r\n";
        assert_eq!(decode(wire).as_deref(), Some(&b"hello, world"[..]));
    }

    #[test]
    fn malformed_bodies_are_refused() {
        assert_eq!(decode(b"zz\r\nhi\r\n0\r\n\r\n"), None);
        assert_eq!(decode(b"9\r\nhi\r\n0\r\n\r\n"), None);
        assert_eq!(decode(b"2\r\nhiXX0\r\n\r\n"), None);
        assert_eq!(decode(b"2\r\nhi\r\n"), None);
    }
}
