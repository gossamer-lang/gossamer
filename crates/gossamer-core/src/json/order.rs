//! The members of a document's objects in key order.
//!
//! Listing, changing, and rendering an object all read its keys in order. A
//! parse that refuses a repeated key compares the keys of every object
//! anyway, so it puts them in order once and keeps the result.

use super::{Tape, TapeKind, TapeNode, unescape_string};

/// The key nodes of every object of a document, in key order, for a document
/// in which no object repeats a key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyOrder {
    /// Where the keys of an object start in `keys`, at half its node's index:
    /// an object takes two nodes at least, so no two share a place.
    starts: Vec<u32>,
    keys: Vec<u32>,
}

/// An object with at most this many members has each key's place counted; a
/// larger one is sorted.
const COUNTED: usize = 8;

impl KeyOrder {
    /// The order of the keys of `tape`, the document `source` read, or `None`
    /// when an object repeats one.
    pub(super) fn of(source: &str, tape: &Tape) -> Option<Self> {
        let keys = Keys {
            source: source.as_bytes(),
            tape,
        };
        let mut order = Self {
            starts: vec![0; tape.nodes.len() / 2 + 1],
            keys: Vec::with_capacity(tape.nodes.len() / 2),
        };
        let mut sorted: Vec<(u64, u32)> = Vec::new();
        for &object in &tape.objects {
            order.starts[object as usize / 2] = order.keys.len() as u32;
            let count = tape.count(object) as usize;
            let mut key = object + 2;
            if count <= COUNTED {
                let mut heads = [0u64; COUNTED];
                let mut nodes = [0u32; COUNTED];
                for at in 0..count {
                    heads[at] = keys.head(key);
                    nodes[at] = key;
                    key = tape.extent(key + 1);
                }
                if let Some(places) = places_of(&heads, count) {
                    let mut in_order = [0u32; COUNTED];
                    for at in 0..count {
                        in_order[usize::from(places[at]) % COUNTED] = nodes[at];
                    }
                    order.keys.extend_from_slice(&in_order[..count]);
                    continue;
                }
                sorted.clear();
                sorted.extend(heads.into_iter().zip(nodes).take(count));
            } else {
                sorted.clear();
                for _ in 0..count {
                    sorted.push((keys.head(key), key));
                    key = tape.extent(key + 1);
                }
            }
            sorted.sort_unstable_by(|&a, &b| keys.order(a, b));
            if sorted.windows(2).any(|pair| keys.same(pair[0], pair[1])) {
                return None;
            }
            order.keys.extend(sorted.iter().map(|&(_, key)| key));
        }
        Some(order)
    }

    /// The key nodes of the object at node `object`, which has `count`
    /// members.
    #[inline]
    pub(super) fn of_object(&self, object: u32, count: u32) -> &[u32] {
        let start = self.starts[object as usize / 2] as usize;
        &self.keys[start..start + count as usize]
    }
}

/// The place in order of each of the first `count` of `heads`, or `None` when
/// two are equal and the keys they start have to be compared. Every pair is
/// compared and counted with no branch on the outcome: the keys of a small
/// object come in any order, which a sort would mispredict key after key.
#[inline]
fn places_of(heads: &[u64; COUNTED], count: usize) -> Option<[u8; COUNTED]> {
    let mut places = [0u8; COUNTED];
    let mut equal = false;
    for at in 1..count.min(COUNTED) {
        for before in 0..at {
            let after = heads[before] > heads[at];
            places[before] += u8::from(after);
            places[at] += u8::from(!after);
            equal |= heads[before] == heads[at];
        }
    }
    (!equal).then_some(places)
}

/// The first eight bytes of `text` as one number that orders as they do, a
/// shorter text filled up with zeros.
#[inline]
pub(super) fn head_of(text: &[u8]) -> u64 {
    let mut first = [0u8; 8];
    let taken = text.len().min(8);
    first[..taken].copy_from_slice(&text[..taken]);
    u64::from_be_bytes(first)
}

/// [`head_of`] the `len` bytes of `source` from `start` on. Most keys are not
/// the last thing in their document, so eight bytes are there to load and the
/// ones past the key are cleared.
#[inline]
pub(super) fn head_at(source: &[u8], start: usize, len: usize) -> u64 {
    let rest = &source[start..];
    let Some(eight) = rest.first_chunk::<8>() else {
        return head_of(&rest[..len]);
    };
    let word = u64::from_be_bytes(*eight);
    match len {
        0 => 0,
        1..8 => word & (u64::MAX << (64 - 8 * len)),
        _ => word,
    }
}

/// The keys of a document as they compare: each with its [`head_of`].
struct Keys<'a> {
    source: &'a [u8],
    tape: &'a Tape,
}

impl Keys<'_> {
    /// The bytes between the quotes of the string `node`.
    #[inline]
    fn inner(&self, node: TapeNode) -> &[u8] {
        &self.source[node.start as usize + 1..node.end() as usize - 1]
    }

    /// The text of a key with its escapes resolved.
    fn text(&self, key: u32) -> std::borrow::Cow<'_, [u8]> {
        let node = self.tape.node(key);
        let inner = self.inner(node);
        if node.kind() == TapeKind::StrEscaped {
            // The document is UTF-8 and an escape is ASCII, so the span is too.
            return unescape_string(&String::from_utf8_lossy(inner))
                .into_bytes()
                .into();
        }
        inner.into()
    }

    #[inline]
    fn head(&self, key: u32) -> u64 {
        let node = self.tape.node(key);
        if node.kind() == TapeKind::StrEscaped {
            return head_of(&self.text(key));
        }
        let start = node.start as usize + 1;
        head_at(self.source, start, node.end() as usize - 1 - start)
    }

    fn order(&self, a: (u64, u32), b: (u64, u32)) -> std::cmp::Ordering {
        // UTF-8 orders as its bytes do.
        a.0.cmp(&b.0)
            .then_with(|| self.text(a.1).cmp(&self.text(b.1)))
    }

    #[inline]
    fn same(&self, a: (u64, u32), b: (u64, u32)) -> bool {
        a.0 == b.0 && self.text(a.1) == self.text(b.1)
    }
}
