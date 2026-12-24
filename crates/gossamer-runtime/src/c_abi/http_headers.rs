//! The headers of a request.

/// Capacity a bag keeps from one request to the next.
const KEPT_TEXT: usize = 16 * 1024;

/// Where one header's name and value sit in the bag's text.
#[derive(Debug, Clone, Copy)]
struct Field {
    name: (usize, usize),
    value: (usize, usize),
}

/// A request's headers, their names and values in one buffer.
///
/// Headers read off a connection are kept as they arrived. Reading them sees
/// what the interpreter's `Headers` map holds: names lowercased and in order,
/// the last of equal names alone. A lookup finds that one directly, so only
/// listing the headers sorts them.
#[derive(Debug, Clone, Default)]
pub struct HeaderBag {
    text: String,
    fields: Vec<Field>,
    /// Whether `fields` is as the headers arrived: in that order, names in the
    /// case they were sent in, and perhaps repeated.
    arrived: bool,
}

impl HeaderBag {
    /// The headers `pairs` as a connection delivered them.
    #[must_use]
    pub fn from_arrived(pairs: &[(String, String)]) -> Self {
        let mut bag = Self::from(pairs);
        bag.arrived = true;
        bag
    }

    /// Whether the bag holds no header.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Forgets every header, keeping the buffers of an ordinary request.
    pub fn clear(&mut self) {
        self.fields.clear();
        self.arrived = false;
        if self.text.capacity() > KEPT_TEXT {
            *self = Self::default();
        } else {
            self.text.clear();
        }
    }

    /// The value of the header `name`, compared case-insensitively.
    #[must_use]
    pub fn get(&self, name: impl AsRef<[u8]>) -> Option<&str> {
        let name = name.as_ref();
        let matches = |field: &&Field| self.name(field).as_bytes().eq_ignore_ascii_case(name);
        let field = if self.arrived {
            self.fields.iter().rev().find(matches)
        } else {
            self.fields.iter().find(matches)
        };
        field.map(|field| self.value(field))
    }

    /// The headers as owned pairs, in the order a program lists them.
    #[must_use]
    pub fn to_pairs(&self) -> Vec<(String, String)> {
        let mut settled = std::borrow::Cow::Borrowed(self);
        if self.arrived {
            settled.to_mut().settle();
        }
        settled
            .fields
            .iter()
            .map(|field| {
                let (name, value) = (settled.name(field), settled.value(field));
                (name.to_string(), value.to_string())
            })
            .collect()
    }

    /// Adds a header after the others, whether or not one has its name.
    pub fn push(&mut self, name: &str, value: &str) {
        self.settle();
        self.append(name, value);
    }

    /// Replaces every header called `name` by one with `value`.
    pub fn set(&mut self, name: &str, value: &str) {
        self.settle();
        let text = &self.text;
        self.fields
            .retain(|field| !text[field.name.0..field.name.1].eq_ignore_ascii_case(name));
        self.append(name, value);
    }

    /// Adds the header line `start..stop` of the request head `head` starts
    /// with, whose name ends at `colon`. Answers its name and its value. The
    /// bag reads its lines once [`HeaderBag::arrived`] gives it the head.
    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    pub(crate) fn arrive_line<'a>(
        &mut self,
        head: &'a [u8],
        start: usize,
        colon: usize,
        stop: usize,
    ) -> (&'a [u8], &'a [u8]) {
        let name = trim_ows(head, start, colon);
        let value = trim_ows(head, colon + 1, stop);
        self.fields.push(Field { name, value });
        (&head[name.0..name.1], &head[value.0..value.1])
    }

    /// Takes the text of the head whose lines [`HeaderBag::arrive_line`] added.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn arrived(&mut self, head: &str) {
        self.text.push_str(head);
        self.arrived = true;
    }

    /// Adds a header that arrived after the head.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn arrive(&mut self, name: &str, value: &str) {
        self.append(name, value);
    }

    fn append(&mut self, name: &str, value: &str) {
        let start = self.text.len();
        self.text.push_str(name);
        let middle = self.text.len();
        self.text.push_str(value);
        self.fields.push(Field {
            name: (start, middle),
            value: (middle, self.text.len()),
        });
    }

    fn name(&self, field: &Field) -> &str {
        &self.text[field.name.0..field.name.1]
    }

    fn value(&self, field: &Field) -> &str {
        &self.text[field.value.0..field.value.1]
    }

    /// Puts headers that arrived in the form a program lists them in.
    fn settle(&mut self) {
        if !self.arrived {
            return;
        }
        self.arrived = false;
        for field in &self.fields {
            self.text[field.name.0..field.name.1].make_ascii_lowercase();
        }
        let text = &self.text;
        let name = |field: &Field| &text[field.name.0..field.name.1];
        // The sort is stable and the reversed list starts with the newest, so
        // the first of equal names is the last that arrived.
        self.fields.reverse();
        self.fields.sort_by(|a, b| name(a).cmp(name(b)));
        self.fields
            .dedup_by(|later, kept| name(later) == name(kept));
    }
}

impl From<&[(String, String)]> for HeaderBag {
    fn from(pairs: &[(String, String)]) -> Self {
        let mut bag = Self::default();
        for (name, value) in pairs {
            bag.append(name, value);
        }
        bag
    }
}

/// `start..stop` without the optional whitespace HTTP allows around a header
/// field: spaces and horizontal tabs (RFC 9110 section 5.6.3). Both ends stay
/// next to an ASCII byte, so they are character boundaries.
#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn trim_ows(text: &[u8], mut start: usize, mut stop: usize) -> (usize, usize) {
    let blank = |b: u8| matches!(b, b' ' | b'\t');
    while start < stop && blank(text[start]) {
        start += 1;
    }
    while stop > start && blank(text[stop - 1]) {
        stop -= 1;
    }
    (start, stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn arrived_headers_list_sorted_with_the_last_of_equal_names() {
        let bag = HeaderBag::from_arrived(&pairs(&[
            ("Host", "h"),
            ("X-Dup", "1"),
            ("accept", "*/*"),
            ("x-dup", "2"),
            ("x-dup", "3"),
        ]));
        assert_eq!(
            bag.to_pairs(),
            pairs(&[("accept", "*/*"), ("host", "h"), ("x-dup", "3")])
        );
        assert_eq!(bag.get("X-Dup"), Some("3"));
        assert_eq!(bag.get("missing"), None);
    }

    #[test]
    fn a_header_added_to_arrived_ones_comes_after_them() {
        let mut bag = HeaderBag::from_arrived(&pairs(&[("b", "1"), ("a", "2"), ("b", "3")]));
        bag.push("B", "4");
        assert_eq!(bag.to_pairs(), pairs(&[("a", "2"), ("b", "3"), ("B", "4")]));
        assert_eq!(bag.get("b"), Some("3"));
        bag.set("b", "5");
        assert_eq!(bag.to_pairs(), pairs(&[("a", "2"), ("b", "5")]));
    }

    #[test]
    fn a_large_head_does_not_stay_in_a_cleared_bag() {
        let mut bag = HeaderBag::default();
        bag.push("a", &"x".repeat(KEPT_TEXT + 1));
        bag.clear();
        assert!(bag.is_empty() && bag.text.capacity() <= KEPT_TEXT);
    }
}
