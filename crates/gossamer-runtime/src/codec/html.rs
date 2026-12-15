//! HTML entity escaping for text and attribute values.

/// Escapes `text` for HTML element content and quoted or unquoted attribute
/// values: `&`, `<`, `>`, `"`, `'`, plus `/` and backtick, which close
/// closing-tag and legacy attribute-delimiter parsing edge cases.
#[must_use]
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '/' => out.push_str("&#x2F;"),
            '`' => out.push_str("&#x60;"),
            c => out.push(c),
        }
    }
    out
}

/// Replaces the character references in `text` as an HTML5 parser does in
/// element content: every named reference of the HTML5 table, the legacy
/// names (`&copy`, `&amp`) also without their `;`, and decimal or hex
/// references, whose `;` is optional too. A reference to 0, a surrogate, or
/// past U+10FFFF reads as U+FFFD, and one in 0x80-0x9F as its Windows-1252
/// character. An `&` that starts no reference is kept as written.
#[must_use]
pub fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let read = if let Some(number) = after.strip_prefix('#') {
            numeric_reference(number).map(|(c, len)| {
                out.push(c);
                len + 1
            })
        } else {
            named_reference(after).map(|(text, len)| {
                out.push_str(text);
                len
            })
        };
        if let Some(len) = read {
            rest = &after[len..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// The longest name in the table that `after`, the text past an `&`, starts
/// with: its text and length, the `;` included.
fn named_reference(after: &str) -> Option<(&'static str, usize)> {
    let run = after
        .bytes()
        .take(LONGEST_NAME)
        .take_while(u8::is_ascii_alphanumeric)
        .count();
    if after.as_bytes().get(run) == Some(&b';')
        && let Some(text) = entity(&after[..=run])
    {
        return Some((text, run + 1));
    }
    (1..=run)
        .rev()
        .find_map(|len| entity(&after[..len]).map(|text| (text, len)))
}

/// The longest name in the table, `;` included.
const LONGEST_NAME: usize = 32;

fn entity(name: &str) -> Option<&'static str> {
    super::html_entities::ENTITIES
        .binary_search_by(|(known, _)| known.as_bytes().cmp(name.as_bytes()))
        .ok()
        .map(|at| super::html_entities::ENTITIES[at].1)
}

/// The character a numeric reference stands for and its length, given the
/// text past `&#`.
fn numeric_reference(after: &str) -> Option<(char, usize)> {
    let (radix, start) = match after.as_bytes().first() {
        Some(b'x' | b'X') => (16, 1),
        _ => (10, 0),
    };
    let digits = after[start..]
        .bytes()
        .take_while(|b| char::from(*b).is_digit(radix))
        .count();
    if digits == 0 {
        return None;
    }
    let value = after[start..start + digits]
        .chars()
        .filter_map(|c| c.to_digit(radix))
        .fold(0_u32, |value, digit| {
            value.saturating_mul(radix).saturating_add(digit)
        });
    let end = start + digits;
    let len = if after.as_bytes().get(end) == Some(&b';') {
        end + 1
    } else {
        end
    };
    Some((reference_char(value), len))
}

/// The character the HTML5 parser reads for the code point `value`.
fn reference_char(value: u32) -> char {
    const WINDOWS_1252: [char; 32] = [
        '\u{20AC}', '\u{81}', '\u{201A}', '\u{192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{2C6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8D}', '\u{17D}',
        '\u{8F}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}',
        '\u{2014}', '\u{2DC}', '\u{2122}', '\u{161}', '\u{203A}', '\u{153}', '\u{9D}', '\u{17E}',
        '\u{178}',
    ];
    match value {
        0x80..=0x9F => WINDOWS_1252[(value - 0x80) as usize],
        _ if value == 0 => char::REPLACEMENT_CHARACTER,
        _ => char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER),
    }
}

#[cfg(test)]
mod tests {
    use super::{escape, unescape};

    #[test]
    fn escape_covers_the_defensive_set() {
        assert_eq!(
            escape("<b>Hello & 'World'</b>"),
            "&lt;b&gt;Hello &amp; &#39;World&#39;&lt;&#x2F;b&gt;"
        );
        assert_eq!(escape("a/b`c \"q\""), "a&#x2F;b&#x60;c &quot;q&quot;");
    }

    #[test]
    fn unescape_reads_named_and_numeric_entities() {
        assert_eq!(
            unescape("&lt;b&gt;Hello &amp; World&lt;/b&gt;"),
            "<b>Hello & World</b>"
        );
        assert_eq!(
            unescape("&#65;&#x41;&#X41;&apos;&#39;&nbsp;"),
            "AAA''\u{A0}"
        );
    }

    #[test]
    fn unescape_reads_the_whole_html5_table() {
        assert_eq!(
            unescape("&copy; &ouml;&Ouml; &hellip;&euro;"),
            "\u{A9} \u{F6}\u{D6} \u{2026}\u{20AC}"
        );
        assert_eq!(unescape("&NotEqualTilde;&fjlig;"), "\u{2242}\u{338}fj");
        assert_eq!(unescape("&CounterClockwiseContourIntegral;"), "\u{2233}");
    }

    #[test]
    fn unescape_reads_legacy_names_and_numbers_without_a_semicolon() {
        assert_eq!(unescape("&copy 2026 &amp &lt;"), "\u{A9} 2026 & <");
        assert_eq!(unescape("&notit; &notin;"), "\u{AC}it; \u{2209}");
        assert_eq!(unescape("&#65B &#x41g"), "AB Ag");
        assert_eq!(unescape("&hellip"), "&hellip");
    }

    #[test]
    fn unescape_replaces_references_to_no_character() {
        assert_eq!(
            unescape("&#0;&#xD800;&#1114112;&#99999999999999;"),
            "\u{FFFD}".repeat(4)
        );
        assert_eq!(unescape("&#x80;&#150;&#x81;"), "\u{20AC}\u{2013}\u{81}");
    }

    #[test]
    fn unescape_keeps_what_is_not_an_entity() {
        assert_eq!(unescape("&&amp;"), "&&");
        assert_eq!(unescape("a & b; c"), "a & b; c");
        assert_eq!(
            unescape("&unknown;&#xZZ;&#;&#x;&#+5;"),
            "&unknown;&#xZZ;&#;&#x;&#+5;"
        );
        assert_eq!(unescape("trailing &"), "trailing &");
        assert_eq!(unescape("&é;"), "&é;");
    }

    #[test]
    fn round_trips_escaped_text() {
        let original = "<script>alert('XSS & \"danger\"');</script>`";
        assert_eq!(unescape(&escape(original)), original);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "a 200,000-byte input is a running-time bound, which Miri interprets far too slowly to measure"
    )]
    fn many_ampersands_stay_linear() {
        let text = "&".repeat(200_000);
        assert_eq!(unescape(&text), text);
    }
}
