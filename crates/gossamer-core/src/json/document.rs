//! A parsed document read where it lies: the walk that checks it records
//! each value's kind, span, and number in a [`Tape`], and every read answers
//! from that tape and the document text what the same read of the document's
//! [`Value`] tree answers: object members in key order with the last of
//! equal keys kept, numbers as the tree holds them.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use super::order::{head_at, head_of};
use super::{Tape, TapeKind, TapeNode, Value};

/// An object with at most this many members is searched in place; a larger
/// one through its sorted member index.
const SCAN_MEMBERS: u32 = 8;

/// The key nodes of an object with at most this many members are put in order
/// on the stack, where a larger object's come from its member index.
const STACK_MEMBERS: usize = 32;

/// The key nodes of an object, in key order, the last of equal keys kept.
type MemberIndex = OnceLock<Box<[u32]>>;

/// An element below this index is reached by stepping from the first; one at
/// or past it through the array's element index.
const SCAN_ELEMENTS: u32 = 8;

/// The element nodes of an array, in document order.
type ElementIndex = OnceLock<Box<[u32]>>;

/// A parsed document: its text, its tape, and each object's member index and
/// each array's element index, built on first need.
#[derive(Debug)]
pub struct ParsedTape {
    text: Box<str>,
    tape: Tape,
    /// One slot per object, the table itself made by the first read that
    /// needs any index.
    members: OnceLock<Box<[MemberIndex]>>,
    /// One slot per array, made like `members`.
    elements: OnceLock<Box<[ElementIndex]>>,
    /// Where the last lookup in an object with a member index found its key:
    /// the object's node above the position in its index. A lookup tries the
    /// position after it first, which is the one a walk of the keys in order
    /// asks for next.
    last_found: AtomicU64,
}

impl ParsedTape {
    /// The document `text` read into `tape`.
    #[must_use]
    pub fn new(text: &str, tape: Tape) -> Self {
        Self {
            text: text.into(),
            tape,
            members: OnceLock::new(),
            elements: OnceLock::new(),
            last_found: AtomicU64::new(u64::MAX),
        }
    }

    /// Whether the parse found that no object repeats a key, so an object's
    /// member count is its count in the tape and the first key that matches
    /// is the member.
    #[inline]
    fn unique_keys(&self) -> bool {
        self.tape.order.is_some()
    }

    /// The number of members of the object at `index`, a repeated key counted
    /// once.
    #[must_use]
    pub fn member_count(&self, index: u32) -> usize {
        let written = self.tape.count(index);
        if self.unique_keys() || written <= 1 {
            written as usize
        } else {
            self.sorted_members(index).len()
        }
    }

    /// The tape the document was read into.
    #[must_use]
    pub fn tape(&self) -> &Tape {
        &self.tape
    }

    /// Node `index` of the tape.
    #[must_use]
    pub fn node(&self, index: u32) -> TapeNode {
        self.tape.node(index)
    }

    /// The text of node `index`.
    #[must_use]
    pub fn span(&self, index: u32) -> &str {
        let node = self.node(index);
        &self.text[node.start as usize..node.end() as usize]
    }

    /// The text of the string at node `index`, escapes resolved.
    #[must_use]
    pub fn string(&self, index: u32) -> Cow<'_, str> {
        let span = self.span(index);
        let inner = &span[1..span.len() - 1];
        match self.node(index).kind() {
            TapeKind::StrEscaped => Cow::Owned(super::unescape_string(inner)),
            _ => Cow::Borrowed(inner),
        }
    }

    /// Indices of the elements of the array at `index`, or of the members'
    /// keys of the object at `index` (each value follows its key).
    #[must_use]
    pub fn children(&self, index: u32) -> Children<'_> {
        Children {
            tape: &self.tape,
            // The first child follows the container's word slot.
            next: index + 2,
            left: self.tape.count(index),
            object: self.node(index).kind() == TapeKind::Object,
        }
    }

    /// The bytes of the string at node `index` when it has no escape: its
    /// text between the quotes.
    #[must_use]
    #[inline]
    pub fn plain_bytes(&self, index: u32) -> Option<&[u8]> {
        let node = self.node(index);
        (node.kind() == TapeKind::Str)
            .then(|| &self.text.as_bytes()[node.start as usize + 1..node.end() as usize - 1])
    }

    /// The first eight bytes of the string at node `index` as one number that
    /// orders as they do, a shorter string filled up with zeros.
    #[inline]
    fn string_head(&self, index: u32) -> u64 {
        match self.plain_bytes(index) {
            Some(text) => {
                let start = self.node(index).start as usize + 1;
                head_at(self.text.as_bytes(), start, text.len())
            }
            None => head_of(self.string(index).as_bytes()),
        }
    }

    /// How the strings at nodes `a` and `b` order.
    fn string_order(&self, a: u32, b: u32) -> std::cmp::Ordering {
        match (self.plain_bytes(a), self.plain_bytes(b)) {
            // UTF-8 orders as its bytes do.
            (Some(a), Some(b)) => a.cmp(b),
            _ => self.string(a).cmp(&self.string(b)),
        }
    }

    /// The key nodes of the object at `index`, in key order, the last of
    /// equal keys kept. A small object's are put in order where the caller
    /// holds them; a larger one's come from its member index.
    #[must_use]
    pub fn sorted_members(&self, index: u32) -> Members<'_> {
        if let Some(order) = &self.tape.order
            && self.node(index).kind() == TapeKind::Object
        {
            return Members::Indexed(order.of_object(index, self.tape.count(index)));
        }
        if self.tape.count(index) as usize > STACK_MEMBERS {
            return Members::Indexed(self.members(index));
        }
        let mut heads = [0u64; STACK_MEMBERS];
        let mut keys = [0u32; STACK_MEMBERS];
        let mut len = 0;
        for key in self.children(index) {
            let head = self.string_head(key);
            // An insertion sort is stable, so equal keys stay in document order.
            let mut at = len;
            while at > 0
                && (heads[at - 1] > head
                    || heads[at - 1] == head && self.string_order(keys[at - 1], key).is_gt())
            {
                heads[at] = heads[at - 1];
                keys[at] = keys[at - 1];
                at -= 1;
            }
            heads[at] = head;
            keys[at] = key;
            len += 1;
        }
        if !self.unique_keys() {
            let mut kept = 0;
            for at in 0..len {
                let repeated = at + 1 < len
                    && heads[at] == heads[at + 1]
                    && self.string_order(keys[at], keys[at + 1]).is_eq();
                if !repeated {
                    keys[kept] = keys[at];
                    kept += 1;
                }
            }
            len = kept;
        }
        Members::Few(keys, len)
    }

    /// The key nodes of the object at `index`, in key order, the last of
    /// equal keys kept.
    pub fn members(&self, index: u32) -> &[u32] {
        let Ok(ordinal) = self.tape.objects.binary_search(&index) else {
            // Only an object has members.
            return &[];
        };
        if let Some(order) = &self.tape.order {
            return order.of_object(index, self.tape.count(index));
        }
        let table = self
            .members
            .get_or_init(|| self.tape.objects.iter().map(|_| OnceLock::new()).collect());
        table[ordinal].get_or_init(|| {
            let mut keys: Vec<u32> = self.children(index).collect();
            if keys
                .iter()
                .all(|&key| self.node(key).kind() == TapeKind::Str)
            {
                // A key with no escape is its text between the quotes, so the keys compare
                // by their bytes in the document.
                let bytes = self.text.as_bytes();
                let name = |key: u32| {
                    let node = self.node(key);
                    &bytes[node.start as usize + 1..node.end() as usize - 1]
                };
                if keys.windows(2).all(|pair| name(pair[0]) < name(pair[1])) {
                    return keys.into_boxed_slice();
                }
                // Each key's first eight bytes as one number that orders as they do, so most
                // comparisons read no text.
                let mut headed: Vec<(u64, u32)> = keys
                    .iter()
                    .map(|&key| (self.string_head(key), key))
                    .collect();
                // A stable sort leaves equal keys in document order, so the last of each
                // run is the member a map stores.
                headed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| name(a.1).cmp(name(b.1))));
                keys.clear();
                for (at, &(_, key)) in headed.iter().enumerate() {
                    let repeated = headed
                        .get(at + 1)
                        .is_some_and(|&(_, next)| name(next) == name(key));
                    if !repeated {
                        keys.push(key);
                    }
                }
                return keys.into_boxed_slice();
            }
            let mut keyed: Vec<(Cow<'_, str>, u32)> =
                keys.iter().map(|&key| (self.string(key), key)).collect();
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
            keyed
                .iter()
                .enumerate()
                .filter(|&(i, (key, _))| keyed.get(i + 1).is_none_or(|next| next.0 != *key))
                .map(|(_, &(_, node))| node)
                .collect()
        })
    }

    /// The node of element `at` of the array at `index`, which has more than
    /// `at` elements.
    #[must_use]
    pub fn element(&self, index: u32, at: u32) -> Option<u32> {
        if at < SCAN_ELEMENTS {
            return self.children(index).nth(at as usize);
        }
        let ordinal = self.tape.arrays.binary_search(&index).ok()?;
        let table = self
            .elements
            .get_or_init(|| self.tape.arrays.iter().map(|_| OnceLock::new()).collect());
        table[ordinal]
            .get_or_init(|| self.children(index).collect())
            .get(at as usize)
            .copied()
    }

    /// Whether the string at node `index` spells `key`.
    #[inline]
    fn key_is(&self, index: u32, key: &[u8]) -> bool {
        match self.plain_bytes(index) {
            Some(bytes) => bytes == key,
            None => self.string(index).as_bytes() == key,
        }
    }

    /// The value of the member `key` of the object at `index`.
    #[must_use]
    pub fn member(&self, index: u32, key: &str) -> Option<u32> {
        self.member_named(index, key.as_bytes())
    }

    /// [`Self::member`] for a key given as its UTF-8 bytes.
    #[must_use]
    pub fn member_named(&self, index: u32, key: &[u8]) -> Option<u32> {
        if self.tape.count(index) <= SCAN_MEMBERS {
            // The last of equal keys is the member, so every key is read
            // unless the document is known to repeat none.
            let mut found = None;
            for k in self.children(index) {
                if self.key_is(k, key) {
                    if self.unique_keys() {
                        return Some(k + 1);
                    }
                    found = Some(k + 1);
                }
            }
            return found;
        }
        let members = self.members(index);
        let found = |at: usize| {
            self.last_found
                .store(u64::from(index) << 32 | at as u64, Ordering::Relaxed);
            members[at] + 1
        };
        let last = self.last_found.load(Ordering::Relaxed);
        let next = (last as u32 as usize).wrapping_add(1);
        if (last >> 32) as u32 == index && members.get(next).is_some_and(|&k| self.key_is(k, key)) {
            return Some(found(next));
        }
        // UTF-8 orders as its bytes do.
        members
            .binary_search_by(|&k| self.string(k).as_bytes().cmp(key))
            .ok()
            .map(found)
    }
}

/// The key nodes of an object in key order.
pub enum Members<'t> {
    /// Those of a small object, and how many there are.
    Few([u32; STACK_MEMBERS], usize),
    /// Those of a larger object, from its member index.
    Indexed(&'t [u32]),
}

impl std::ops::Deref for Members<'_> {
    type Target = [u32];

    fn deref(&self) -> &[u32] {
        match self {
            Self::Few(keys, len) => &keys[..*len],
            Self::Indexed(keys) => keys,
        }
    }
}

/// The children [`ParsedTape::children`] walks: each element of an array, or
/// each key of an object, skipping the value after it.
pub struct Children<'t> {
    tape: &'t Tape,
    next: u32,
    left: u32,
    object: bool,
}

impl Iterator for Children<'_> {
    type Item = u32;

    // A step is two tape reads; a call per member would cost more than the
    // step, and every object read walks its members.
    #[inline]
    fn next(&mut self) -> Option<u32> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let at = self.next;
        self.next = self.tape.extent(at);
        if self.object {
            self.next = self.tape.extent(self.next);
        }
        Some(at)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left as usize, Some(self.left as usize))
    }
}

/// One value of a JSON document, borrowed from the tree or the parsed
/// document that holds it.
#[derive(Debug, Clone, Copy)]
pub enum ValueRef<'a> {
    /// A node of a [`Value`] tree.
    Value(&'a Value),
    /// Node `.1` of a parsed document.
    Tape(&'a ParsedTape, u32),
}

impl<'a> ValueRef<'a> {
    fn kind(self) -> Option<TapeKind> {
        match self {
            Self::Value(_) => None,
            Self::Tape(t, i) => Some(t.node(i).kind()),
        }
    }

    /// Whether this is `null`.
    #[must_use]
    pub fn is_null(self) -> bool {
        match self {
            Self::Value(v) => matches!(v, Value::Null),
            Self::Tape(..) => self.kind() == Some(TapeKind::Null),
        }
    }

    /// Whether this is an array.
    #[must_use]
    pub fn is_array(self) -> bool {
        match self {
            Self::Value(v) => matches!(v, Value::Array(_)),
            Self::Tape(..) => self.kind() == Some(TapeKind::Array),
        }
    }

    /// Whether this is an object.
    #[must_use]
    pub fn is_object(self) -> bool {
        match self {
            Self::Value(v) => matches!(v, Value::Object(_)),
            Self::Tape(..) => self.kind() == Some(TapeKind::Object),
        }
    }

    /// The value of a boolean.
    #[must_use]
    pub fn as_bool(self) -> Option<bool> {
        match self {
            Self::Value(Value::Bool(b)) => Some(*b),
            Self::Value(_) => None,
            Self::Tape(..) => match self.kind() {
                Some(TapeKind::True) => Some(true),
                Some(TapeKind::False) => Some(false),
                _ => None,
            },
        }
    }

    /// The value of a number, as the tree holds it: `Int`, `Uint`, or
    /// `Number`.
    #[must_use]
    pub fn number(self) -> Option<Value> {
        match self {
            Self::Value(v @ (Value::Int(_) | Value::Uint(_) | Value::Number(_))) => Some(v.clone()),
            Self::Value(_) => None,
            Self::Tape(t, i) => match t.node(i).kind() {
                TapeKind::Int => Some(Value::Int(t.tape().word(i).cast_signed())),
                TapeKind::Uint => Some(Value::Uint(t.tape().word(i))),
                TapeKind::Float => Some(Value::Number(f64::from_bits(t.tape().word(i)))),
                _ => None,
            },
        }
    }

    /// The text of a string.
    #[must_use]
    pub fn string(self) -> Option<Cow<'a, str>> {
        match self {
            Self::Value(Value::String(s)) => Some(Cow::Borrowed(s)),
            Self::Value(_) => None,
            Self::Tape(t, i) => matches!(t.node(i).kind(), TapeKind::Str | TapeKind::StrEscaped)
                .then(|| t.string(i)),
        }
    }

    /// The number of elements of an array or members of an object; zero for
    /// anything else.
    #[must_use]
    pub fn len(self) -> usize {
        match self {
            Self::Value(Value::Array(a)) => a.len(),
            Self::Value(Value::Object(o)) => o.len(),
            Self::Value(_) => 0,
            Self::Tape(t, i) => match t.node(i).kind() {
                TapeKind::Array => t.tape().count(i) as usize,
                TapeKind::Object if t.tape().count(i) <= 1 => t.tape().count(i) as usize,
                TapeKind::Object => t.member_count(i),
                _ => 0,
            },
        }
    }

    /// Whether [`Self::len`] is zero.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// The member `key` of an object.
    #[must_use]
    pub fn get(self, key: &str) -> Option<Self> {
        match self {
            Self::Value(Value::Object(entries)) => entries.get(key).map(Self::Value),
            Self::Value(_) => None,
            Self::Tape(t, i) if t.node(i).kind() == TapeKind::Object => {
                t.member(i, key).map(|value| Self::Tape(t, value))
            }
            Self::Tape(..) => None,
        }
    }

    /// Element `index` of an array.
    #[must_use]
    pub fn at(self, index: usize) -> Option<Self> {
        match self {
            Self::Value(Value::Array(items)) => items.get(index).map(Self::Value),
            Self::Value(_) => None,
            Self::Tape(t, i) if t.node(i).kind() == TapeKind::Array => {
                let index = u32::try_from(index).ok()?;
                if index >= t.tape().count(i) {
                    return None;
                }
                t.element(i, index).map(|at| Self::Tape(t, at))
            }
            Self::Tape(..) => None,
        }
    }

    /// The value an RFC 6901 JSON Pointer names below this one.
    #[must_use]
    pub fn pointer(self, pointer: &str) -> Option<Self> {
        super::pointer_tokens(pointer)?
            .iter()
            .try_fold(self, |at, token| {
                if at.is_array() {
                    at.at(super::pointer_index(token)?)
                } else {
                    at.get(token)
                }
            })
    }

    /// The elements of an array.
    #[must_use]
    pub fn items(self) -> Option<Vec<Self>> {
        match self {
            Self::Value(Value::Array(items)) => Some(items.iter().map(Self::Value).collect()),
            Self::Value(_) => None,
            Self::Tape(t, i) if t.node(i).kind() == TapeKind::Array => {
                Some(t.children(i).map(|at| Self::Tape(t, at)).collect())
            }
            Self::Tape(..) => None,
        }
    }

    /// The members of an object in key order, the last of equal keys kept.
    #[must_use]
    pub fn entries(self) -> Option<Vec<(Cow<'a, str>, Self)>> {
        match self {
            Self::Value(Value::Object(entries)) => Some(
                entries
                    .iter()
                    .map(|(k, v)| (Cow::Borrowed(k.as_str()), Self::Value(v)))
                    .collect(),
            ),
            Self::Value(_) => None,
            Self::Tape(t, i) if t.node(i).kind() == TapeKind::Object => Some(
                t.sorted_members(i)
                    .iter()
                    .map(|&k| (t.string(k), Self::Tape(t, k + 1)))
                    .collect(),
            ),
            Self::Tape(..) => None,
        }
    }

    /// The value as a tree of its own.
    #[must_use]
    pub fn to_value(self) -> Value {
        match self {
            Self::Value(v) => v.clone(),
            Self::Tape(t, i) => match t.node(i).kind() {
                TapeKind::Null => Value::Null,
                TapeKind::True => Value::Bool(true),
                TapeKind::False => Value::Bool(false),
                TapeKind::Int | TapeKind::Uint | TapeKind::Float => {
                    self.number().unwrap_or(Value::Null)
                }
                TapeKind::Str | TapeKind::StrEscaped => Value::String(t.string(i).into_owned()),
                TapeKind::Array => Value::Array(
                    t.children(i)
                        .map(|at| Self::Tape(t, at).to_value())
                        .collect(),
                ),
                // A later key replaces an earlier equal one, as the tree keeps
                // the last.
                TapeKind::Object => Value::Object(
                    t.children(i)
                        .map(|k| (t.string(k).into_owned(), Self::Tape(t, k + 1).to_value()))
                        .collect::<BTreeMap<_, _>>(),
                ),
            },
        }
    }

    /// The value as a tree, borrowed when it is one.
    #[must_use]
    pub fn as_value(self) -> Cow<'a, Value> {
        match self {
            Self::Value(v) => Cow::Borrowed(v),
            Self::Tape(..) => Cow::Owned(self.to_value()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ParsedTape, ValueRef};

    fn reads_alike(text: &str) {
        let (source, tape) = super::super::validate_to_tape(text.as_bytes()).unwrap();
        let doc = ParsedTape::new(source, tape.unwrap());
        // A tape keeps the last of equal keys.
        let tree = super::super::parse_with(text, super::super::DuplicateKeys::UseLast).unwrap();
        assert_eq!(ValueRef::Tape(&doc, 0).to_value(), tree, "{text}");
        let (a, b) = (ValueRef::Tape(&doc, 0), ValueRef::Value(&tree));
        assert_eq!(a.len(), b.len(), "{text}");
        assert_eq!(
            a.entries().map(|e| e
                .into_iter()
                .map(|(k, v)| (k.into_owned(), v.to_value()))
                .collect::<Vec<_>>()),
            b.entries().map(|e| e
                .into_iter()
                .map(|(k, v)| (k.into_owned(), v.to_value()))
                .collect::<Vec<_>>()),
            "{text}"
        );
    }

    #[test]
    fn a_tape_reads_as_the_tree_of_the_same_text() {
        for text in [
            r#"{"b": 1, "a": [true, false, null], "c": {"x": "y\né"}}"#,
            "[1, -2, 18446744073709551615, 1.5, -0, 1e3, 123456789012345678901234567890]",
            r#""😀 and \"quoted\"""#,
            "[]",
            "{}",
            r#"{"k1": 1, "k2": 2, "k3": 3, "k4": 4, "k5": 5, "k6": 6, "k7": 7, "k8": 8, "k9": 9, "k0": 0}"#,
        ] {
            reads_alike(text);
        }
    }

    /// The keys of every object of `text` as a parse that orders them lists
    /// them, and as a read that sorts each object by itself does.
    fn keys_both_ways(text: &str) -> [Vec<Vec<String>>; 2] {
        let parsed = |duplicates| {
            let (source, tape) =
                super::super::parse_to_tape(text.as_bytes(), duplicates).expect("parses");
            let doc = ParsedTape::new(source, tape.expect("short"));
            let objects = doc.tape().objects.clone();
            objects
                .iter()
                .map(|&object| {
                    let members = doc.sorted_members(object);
                    members
                        .iter()
                        .map(|&k| doc.string(k).into_owned())
                        .collect()
                })
                .collect()
        };
        [
            parsed(super::super::DuplicateKeys::Error),
            parsed(super::super::DuplicateKeys::UseLast),
        ]
    }

    #[test]
    fn keys_ordered_by_the_parse_are_the_ones_each_object_sorts_to() {
        let many = |count: usize| {
            // A step coprime to the count visits every key out of order.
            let members: Vec<String> = (0..count)
                .map(|i| format!("\"key{:03}\": {i}", i * 37 % count))
                .collect();
            format!("{{{}}}", members.join(","))
        };
        for text in [
            r#"{"b": {"z": 1, "y": 2}, "a": [{"": 0, "\u0000": 1}], "ab": {}}"#.to_string(),
            r#"{"aaaaaaaab": 1, "aaaaaaaaa": 2, "aaaaaaaa": 3, "aaaaaaa": 4}"#.to_string(),
            r#"{"\u00e9": 1, "e": 2, "\u0061b": 3, "aa": 4, "é2": 5, "日本語のキー": 6}"#
                .to_string(),
            r#"{"a\u0000": 1, "a": 2}"#.to_string(),
            // One record after another: the same keys, the same keys in another
            // order, keys that differ past their first eight bytes, and the
            // same count of other keys.
            r#"[{"b": 1, "a": 2, "c": 3}, {"b": 4, "a": 5, "c": 6}, {"c": 1, "b": 2, "a": 3}]"#
                .to_string(),
            r#"[{"b": 1, "a": 2}, {"b": 1, "ab": 2}, {"a": 1, "b": 2}, {"B": 1, "A": 2}]"#
                .to_string(),
            r#"[{"customer_b": 1, "customer_a": 2}, {"customer_a": 1, "customer_b": 2}]"#
                .to_string(),
            r#"[{"zz": 1, "customer_b": 2}, {"zz": 1, "customer_a": 2}, {"zz": 1, "customer": 2}]"#
                .to_string(),
            many(3),
            many(24),
            many(31),
            many(32),
            many(25),
            many(26),
            many(33),
            many(100),
        ] {
            let [ordered, sorted] = keys_both_ways(&text);
            assert_eq!(ordered, sorted, "{text}");
            for keys in ordered {
                assert!(keys.windows(2).all(|pair| pair[0] < pair[1]), "{keys:?}");
            }
        }
    }

    #[test]
    fn a_repeated_key_is_refused_however_it_is_spelled() {
        let wide = |last: &str| {
            let members: Vec<String> = (0..40).map(|i| format!("\"k{i}\": 0")).collect();
            format!("{{{}, \"{last}\": 1}}", members.join(","))
        };
        for (text, key) in [
            (r#"{"a": 1, "b": 2, "a": 3}"#.to_string(), "a"),
            (r#"{"a": 1, "\u0061": 2}"#.to_string(), "a"),
            (
                r#"[{"longer than eight": 1, "longer than eight": 2}]"#.to_string(),
                "longer than eight",
            ),
            (wide("k7"), "k7"),
            (r#"[{"a": 1, "b": 2}, {"a": 1, "a": 2}]"#.to_string(), "a"),
            (
                r#"[{"customer_a": 1, "b": 2}, {"customer_a": 1, "customer_a": 2}]"#.to_string(),
                "customer_a",
            ),
        ] {
            let error =
                super::super::parse_to_tape(text.as_bytes(), super::super::DuplicateKeys::Error)
                    .expect_err("a key repeats");
            assert!(
                error
                    .to_string()
                    .contains(&format!("duplicate key `{key}`")),
                "{error}"
            );
        }
        assert!(
            super::super::parse_to_tape(wide("k40").as_bytes(), super::super::DuplicateKeys::Error)
                .is_ok()
        );
    }

    #[test]
    fn a_member_is_found_by_its_key_however_the_document_spells_it() {
        let text = r#"{"name": 1, "n\u0061me2": 2, "na": 3, "name": 4, "é": 5, "\u00e9x": 6}"#;
        let (source, tape) = super::super::validate_to_tape(text.as_bytes()).unwrap();
        let doc = ParsedTape::new(source, tape.unwrap());
        let number = |key: &str| doc.member(0, key).map(|at| doc.span(at).to_string());
        // The last of equal keys is the member.
        assert_eq!(number("name").as_deref(), Some("4"));
        assert_eq!(number("name2").as_deref(), Some("2"));
        assert_eq!(number("na").as_deref(), Some("3"));
        assert_eq!(number("é").as_deref(), Some("5"));
        assert_eq!(number("éx").as_deref(), Some("6"));
        assert_eq!(number("nam"), None);
        assert_eq!(number("n\\u0061me2"), None);
    }

    #[test]
    fn members_come_in_key_order_with_the_last_of_equal_keys() {
        for text in [
            r#"{"ab!": 1, "ab": 2, "b": 3, "a": 4, "ab": 5, " ": 6, "": 7}"#,
            r#"{"a": 1, "ab": 2, "b": 3}"#,
            r#"{"b": 1, "a\tb": 2, "a": 3, "a\u0041": 4, "aA": 5}"#,
            r#"{"é": 1, "z": 2, "😀": 3, "e": 4}"#,
        ] {
            reads_alike(text);
        }
    }

    #[test]
    fn reads_reach_members_elements_and_pointers() {
        let text = r#"{"a": [10, {"b": "x"}], "n": null}"#;
        let (source, tape) = super::super::validate_to_tape(text.as_bytes()).unwrap();
        let doc = ParsedTape::new(source, tape.unwrap());
        let root = ValueRef::Tape(&doc, 0);
        assert!(root.get("n").is_some_and(ValueRef::is_null));
        assert_eq!(
            root.pointer("/a/1/b").and_then(ValueRef::string).as_deref(),
            Some("x")
        );
        assert_eq!(
            root.get("a")
                .and_then(|a| a.at(0))
                .and_then(ValueRef::number),
            Some(super::Value::Int(10))
        );
        assert!(root.get("a").and_then(|a| a.at(2)).is_none());
        assert!(root.get("zz").is_none());
    }
}
