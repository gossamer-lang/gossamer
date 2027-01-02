//! JSON as the language defines it: the dynamic [`Value`], the grammar and
//! limits a document is read under, and the diagnostic a rejected one
//! reports. The bytecode VM parses into [`Value`] with [`parse`]; native
//! builds check a document with [`validate`] before materializing it, so every
//! tier accepts, rejects, and describes the same documents the same way.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use thiserror::Error;

pub use document::{Children, ParsedTape, ValueRef};
pub use order::KeyOrder;

mod document;
mod order;
mod scan;
pub mod typed;
mod walk;

/// Default cap on parser nesting depth, as `serde_json`'s recursion limit -
/// guards the recursive descent against stack exhaustion from adversarial
/// input.
pub const DEFAULT_MAX_DEPTH: usize = 128;

/// Default cap on document byte length: none, as neither `serde_json` nor
/// Go's `encoding/json` has one. A program bounds untrusted input where its
/// bytes arrive, or sets a cap with [`set_max_size`].
pub const DEFAULT_MAX_SIZE: usize = usize::MAX;

static MAX_DEPTH: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_DEPTH);
static MAX_SIZE: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_SIZE);

/// Overrides the process-wide cap on parser nesting depth.
pub fn set_max_depth(n: usize) {
    MAX_DEPTH.store(n, Ordering::Relaxed);
}

/// Overrides the process-wide cap on input byte length.
pub fn set_max_size(n: usize) {
    MAX_SIZE.store(n, Ordering::Relaxed);
}

/// The reference tokens of an RFC 6901 JSON Pointer, `~1` and `~0`
/// unescaped, or `None` when `pointer` is neither empty nor starts with `/`.
#[must_use]
pub fn pointer_tokens(pointer: &str) -> Option<Vec<String>> {
    if pointer.is_empty() {
        return Some(Vec::new());
    }
    let rest = pointer.strip_prefix('/')?;
    Some(
        rest.split('/')
            .map(|token| token.replace("~1", "/").replace("~0", "~"))
            .collect(),
    )
}

/// The array index a JSON Pointer token names: decimal digits with no
/// leading zero (`0` itself excepted). `-`, which names the element past
/// the end, names nothing to read.
#[must_use]
pub fn pointer_index(token: &str) -> Option<usize> {
    let digits = !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit());
    let canonical = token == "0" || !token.starts_with('0');
    if digits && canonical {
        token.parse().ok()
    } else {
        None
    }
}

/// The value `pointer` names inside `value`.
#[must_use]
pub fn pointer<'a>(value: &'a Value, pointer: &str) -> Option<&'a Value> {
    pointer_tokens(pointer)?
        .iter()
        .try_fold(value, |at, token| match at {
            Value::Object(members) => members.get(token.as_str()),
            Value::Array(items) => items.get(pointer_index(token)?),
            _ => None,
        })
}

/// A cap as `json::set_max_size` / `set_max_depth` take it from a program:
/// a positive count, or no cap for 0 or less.
#[must_use]
pub fn cap_from_program(n: i64) -> usize {
    usize::try_from(n)
        .ok()
        .filter(|&n| n > 0)
        .unwrap_or(usize::MAX)
}

/// Returns the current cap on parser nesting depth.
#[must_use]
pub fn max_depth() -> usize {
    MAX_DEPTH.load(Ordering::Relaxed)
}

/// Returns the current cap on input byte length.
#[must_use]
pub fn max_size() -> usize {
    MAX_SIZE.load(Ordering::Relaxed)
}

/// Dynamically typed JSON value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// `null`.
    Null,
    /// `true` / `false`.
    Bool(bool),
    /// Integer literal that fits an `i64`, preserved exactly. Kept
    /// distinct from `Number` so large integers (above 2^53) round-trip
    /// without the precision loss an `f64` would impose and so `100`
    /// renders without a trailing `.0`, matching `serde_json`.
    Int(i64),
    /// Integer above `i64::MAX` that fits a `u64`, preserved exactly so an
    /// unsigned value renders with its own digits.
    Uint(u64),
    /// Non-integer numeric literal (has a fractional part or exponent),
    /// or an integer too large for `u64`, preserved as `f64`.
    Number(f64),
    /// UTF-8 string.
    String(String),
    /// Ordered array.
    Array(Vec<Value>),
    /// Object keyed by field name, iteration order sorted.
    Object(BTreeMap<String, Value>),
}

/// Error returned by [`parse`]. Carries one-based line and column so
/// downstream tooling can produce pointed diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message} at {line}:{column}")]
pub struct Error {
    /// Human-readable explanation of the failure.
    pub message: String,
    /// One-based line number of the offending character.
    pub line: u32,
    /// One-based column number of the offending character.
    pub column: u32,
}

/// The `i64` an integral `f64` equals, or `None` when it is fractional or
/// outside `i64`. The upper bound is exclusive at 2^63: `i64::MAX as f64`
/// rounds up to 2^63, which no `i64` holds.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "the range check above the cast leaves only values an i64 holds exactly"
)]
pub fn integral_i64(f: f64) -> Option<i64> {
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    (f.fract() == 0.0 && (-TWO_POW_63..TWO_POW_63).contains(&f)).then_some(f as i64)
}

/// The `u64` a non-negative integral `f64` equals, or `None` when it is
/// fractional or outside `u64`. The upper bound is exclusive at 2^64, which
/// `u64::MAX as f64` rounds up to.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the range check above the cast leaves only values a u64 holds exactly"
)]
pub fn integral_u64(f: f64) -> Option<u64> {
    const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0;
    (f.fract() == 0.0 && (0.0..TWO_POW_64).contains(&f)).then_some(f as u64)
}

/// What a key an object repeats reads as. JSON leaves it open (RFC 8259
/// section 4), and readers that disagree on it read one document two ways, so
/// a repeated key is refused unless the program chooses a value for it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateKeys {
    /// A repeated key is an error naming it.
    #[default]
    Error,
    /// The key's first value is kept.
    UseFirst,
    /// The key's last value is kept.
    UseLast,
}

impl DuplicateKeys {
    /// The policy a program's `DuplicateKeys` value stands for, by its
    /// declaration order (`Error`, `UseFirst`, `UseLast`).
    #[must_use]
    pub fn from_index(index: i64) -> Self {
        match index {
            1 => Self::UseFirst,
            2 => Self::UseLast,
            _ => Self::Error,
        }
    }
}

/// Parses a JSON document into a [`Value`], refusing a repeated key.
pub fn parse(source: &str) -> Result<Value, Error> {
    parse_with(source, DuplicateKeys::Error)
}

/// Parses a JSON document into a [`Value`], reading a repeated key as
/// `duplicates` says.
pub fn parse_with(source: &str, duplicates: DuplicateKeys) -> Result<Value, Error> {
    let cap = max_size();
    if source.len() > cap {
        return Err(Error {
            message: format!("input exceeds max_size ({} > {cap})", source.len()),
            line: 1,
            column: 1,
        });
    }
    let mut parser = Parser::new(source);
    parser.duplicates = duplicates;
    parser.skip_whitespace();
    let value = parser.parse_value()?;
    parser.skip_whitespace();
    if parser.cursor < parser.bytes.len() {
        return Err(parser.error("trailing input"));
    }
    Ok(value)
}

/// Checks that `bytes` is a JSON document under the current limits without
/// building it, answering the document as text, or the error [`parse`] would
/// report for it.
///
/// # Errors
///
/// The first grammar, encoding, or limit violation, with its position.
pub fn validate(bytes: &[u8]) -> Result<&str, Error> {
    validate_with(bytes, None).map(|(source, _)| source)
}

/// Each object and array of a document: its opening offset and the offset
/// just past its close, in document order.
pub type ContainerSpans = Vec<(usize, usize)>;

/// [`validate`], also answering every object and array in the document as
/// its opening offset and the offset just past its close, in document order,
/// so a reader can step over a container without scanning it again.
///
/// # Errors
///
/// The error [`validate`] reports.
pub fn validate_with_containers(bytes: &[u8]) -> Result<(&str, ContainerSpans), Error> {
    validate_with(bytes, Some(Vec::new()))
        .map(|(source, containers)| (source, containers.unwrap_or_default()))
}

/// [`validate`] for a document already known to be UTF-8: whether it is one
/// JSON value, as [`parse`] reads it, without building anything.
///
/// # Errors
///
/// The error [`validate`] reports, apart from an encoding one.
pub fn validate_str(source: &str) -> Result<(), Error> {
    check_size(source.as_bytes())?;
    // The fast loop reads a well-formed document once; only one it stops
    // short in is read again by the checking walk, for its error.
    if walk::well_formed(source, max_depth()) {
        return Ok(());
    }
    validate_source(source, None).map(|_| ())
}

/// [`validate_with_containers`] for a document already known to be UTF-8.
///
/// # Errors
///
/// The error [`validate`] reports, apart from an encoding one.
pub fn validate_str_with_containers(source: &str) -> Result<ContainerSpans, Error> {
    check_size(source.as_bytes())?;
    validate_source(source, Some(Vec::new())).map(Option::unwrap_or_default)
}

/// What one [`TapeNode`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TapeKind {
    /// `null`.
    Null,
    /// `false`.
    False,
    /// `true`.
    True,
    /// An integer that fits an `i64`, its bits in [`Tape::word`].
    Int,
    /// An integer above `i64::MAX` that fits a `u64`, in [`Tape::word`].
    Uint,
    /// Any other number, the bits of its `f64` in [`Tape::word`].
    Float,
    /// A string with no escape: its text is the span inside the quotes.
    Str,
    /// A string holding at least one escape.
    StrEscaped,
    /// An array: [`Tape::extent`] and [`Tape::count`] apply.
    Array,
    /// An object: [`Tape::extent`] and [`Tape::count`] apply. Its
    /// members follow it as key, value pairs.
    Object,
}

impl TapeKind {
    /// The kind whose discriminant is `bits`. Written as a match so that it
    /// compiles to `bits` itself, where a table would be a load for every
    /// node read.
    #[inline]
    const fn from_bits(bits: u32) -> Self {
        match bits {
            1 => Self::False,
            2 => Self::True,
            3 => Self::Int,
            4 => Self::Uint,
            5 => Self::Float,
            6 => Self::Str,
            7 => Self::StrEscaped,
            8 => Self::Array,
            9 => Self::Object,
            _ => Self::Null,
        }
    }
}

/// Bits of [`TapeNode`]'s packed word that hold a value's byte length; the
/// kind sits above them.
const LEN_BITS: u32 = 28;

/// The longest document a [`Tape`] reads: every offset and length fits the
/// node's packed fields.
pub const TAPE_MAX_LEN: usize = (1 << LEN_BITS) - 1;

/// One value of a document read into a [`Tape`], in document order: a
/// container comes before everything it holds. A number or a container is
/// followed by one more slot holding its [`Tape::word`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TapeNode {
    /// Offset of the value's first byte in the document.
    pub start: u32,
    /// The kind (high bits) and the byte length (low [`LEN_BITS`] bits).
    packed: u32,
}

impl TapeNode {
    fn new(kind: TapeKind, start: u32, len: u32) -> Self {
        Self {
            start,
            packed: ((kind as u32) << LEN_BITS) | len,
        }
    }

    fn from_word(word: u64) -> Self {
        Self {
            start: word as u32,
            packed: (word >> 32) as u32,
        }
    }

    fn word(self) -> u64 {
        u64::from(self.start) | (u64::from(self.packed) << 32)
    }

    /// What the value is.
    #[must_use]
    #[inline]
    pub fn kind(&self) -> TapeKind {
        TapeKind::from_bits(self.packed >> LEN_BITS)
    }

    /// Offset just past the value's last byte.
    #[must_use]
    #[inline]
    pub fn end(&self) -> u32 {
        self.start + (self.packed & ((1 << LEN_BITS) - 1))
    }
}

impl TapeKind {
    /// Whether a value of this kind carries a [`Tape::word`].
    fn has_word(self) -> bool {
        matches!(
            self,
            Self::Int | Self::Uint | Self::Float | Self::Array | Self::Object
        )
    }
}

/// A document's values in document order, built by the walk that checks it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tape {
    /// Every value, the root first, each number's and container's word in
    /// the slot after it.
    pub nodes: Vec<TapeNode>,
    /// The index of every object node, ascending.
    pub objects: Vec<u32>,
    /// The index of every array node, ascending.
    pub arrays: Vec<u32>,
    /// Every object's keys in order, when the document was read by a parse
    /// that found no object repeating one.
    pub order: Option<KeyOrder>,
}

impl Tape {
    /// The value at `index`, which a walk of the tape answered.
    #[must_use]
    #[inline]
    pub fn node(&self, index: u32) -> TapeNode {
        self.nodes[index as usize]
    }

    /// A number's bits, or a container's extent (low half) and member or
    /// element count (high half).
    #[must_use]
    #[inline]
    pub fn word(&self, index: u32) -> u64 {
        self.nodes[index as usize + 1].word()
    }

    /// Index of the first node past the value at `index` and everything it
    /// holds.
    #[must_use]
    #[inline]
    pub fn extent(&self, index: u32) -> u32 {
        match self.node(index).kind() {
            TapeKind::Array | TapeKind::Object => self.word(index) as u32,
            TapeKind::Int | TapeKind::Uint | TapeKind::Float => index + 2,
            _ => index + 1,
        }
    }

    /// Elements of the array, or members of the object (duplicates
    /// included), at `index`.
    #[must_use]
    #[inline]
    pub fn count(&self, index: u32) -> u32 {
        (self.word(index) >> 32) as u32
    }
}

/// The first key an object of `tape` repeats, with the byte offset of its
/// repetition, in document order of the repetitions.
#[must_use]
pub fn tape_duplicate_key(source: &str, tape: &Tape) -> Option<(String, usize)> {
    /// An object with at most this many members is searched pairwise; a
    /// larger one through a set.
    const PAIRWISE: u32 = 16;
    let key_text = |node: TapeNode| -> std::borrow::Cow<'_, str> {
        let raw = &source[node.start as usize + 1..node.end() as usize - 1];
        if node.kind() == TapeKind::StrEscaped {
            std::borrow::Cow::Owned(unescape_string(raw))
        } else {
            std::borrow::Cow::Borrowed(raw)
        }
    };
    let mut first: Option<(String, usize)> = None;
    let mut seen: std::collections::HashSet<std::borrow::Cow<'_, str>> =
        std::collections::HashSet::new();
    let bytes = source.as_bytes();
    let raw = |n: TapeNode| &bytes[n.start as usize..n.end() as usize];
    // A key's first eight bytes, quote included, read as one word, with its
    // length in the top bits: two keys written alike have the same
    // fingerprint, so the bytes of two keys are compared only when theirs
    // agree.
    let fingerprint = |n: TapeNode| -> u64 {
        let (start, len) = (n.start as usize, (n.end() - n.start) as usize);
        let rest = &bytes[start..];
        let head = match rest.first_chunk::<8>() {
            Some(eight) => u64::from_le_bytes(*eight),
            None => rest
                .iter()
                .rev()
                .fold(0, |word, &b| (word << 8) | u64::from(b)),
        };
        let kept = if len >= 8 {
            head
        } else {
            head & ((1 << (8 * len)) - 1)
        };
        kept ^ (len as u64).rotate_right(16)
    };
    let mut keys: Vec<(u64, TapeNode)> = Vec::new();
    for &object in &tape.objects {
        let members = tape.count(object);
        if members < 2 {
            continue;
        }
        let mut key = object + 2;
        let mut repeated = None;
        if members <= PAIRWISE {
            keys.clear();
            let mut escaped = false;
            for _ in 0..members {
                let node = tape.node(key);
                let print = fingerprint(node);
                // Two keys without an escape are equal exactly when their
                // spans are; once a key with one is met, keys are compared as
                // they read.
                escaped |= node.kind() == TapeKind::StrEscaped;
                let same = if escaped {
                    repeats_as_read(&key_text, &keys, node)
                } else {
                    keys.iter().any(|&(earlier_print, earlier)| {
                        earlier_print == print && raw(earlier) == raw(node)
                    })
                };
                if same {
                    repeated = Some(node);
                    break;
                }
                keys.push((print, node));
                key = tape.extent(key + 1);
            }
        } else {
            seen.clear();
            for _ in 0..members {
                let node = tape.node(key);
                let text = key_text(node);
                if seen.contains(&text) {
                    repeated = Some(node);
                    break;
                }
                seen.insert(text);
                key = tape.extent(key + 1);
            }
        }
        if let Some(node) = repeated {
            let at = node.start as usize;
            if first.as_ref().is_none_or(|(_, earlier)| at < *earlier) {
                first = Some((key_text(node).into_owned(), at));
            }
        }
    }
    first
}

/// Whether `node` reads as one of `keys`, comparing each key as it reads
/// with its escapes undone. Kept out of line: a document's keys almost never
/// hold an escape.
#[cold]
#[inline(never)]
fn repeats_as_read<'a>(
    key_text: &impl Fn(TapeNode) -> std::borrow::Cow<'a, str>,
    keys: &[(u64, TapeNode)],
    node: TapeNode,
) -> bool {
    let text = key_text(node);
    keys.iter().any(|&(_, earlier)| key_text(earlier) == text)
}

/// Whether an object of `source`, a document [`validate`] accepted into
/// `tape` (`None` for one too long for a tape), repeats a key.
#[must_use]
pub fn has_duplicate_key(source: &str, tape: Option<&Tape>) -> bool {
    match tape {
        Some(tape) => tape_duplicate_key(source, tape).is_some(),
        None => validate_source_with(source, None, DuplicateKeys::Error).is_err(),
    }
}

/// [`validate`], also reading the document into a [`Tape`] in the same walk.
/// A document longer than [`TAPE_MAX_LEN`] bytes answers no tape: its
/// offsets do not fit one.
///
/// # Errors
///
/// The error [`validate`] reports.
pub fn validate_to_tape(bytes: &[u8]) -> Result<(&str, Option<Tape>), Error> {
    check_size(bytes)?;
    let source = utf8_source(bytes)?;
    if source.len() > TAPE_MAX_LEN {
        validate_source(source, None)?;
        return Ok((source, None));
    }
    tape_of(source).map(|tape| (source, Some(tape)))
}

/// [`validate_to_tape`] for `json::parse`, which refuses a repeated key when
/// `duplicates` is [`DuplicateKeys::Error`].
///
/// # Errors
///
/// The error [`validate`] reports, or a repeated key with its position.
pub fn parse_to_tape(
    bytes: &[u8],
    duplicates: DuplicateKeys,
) -> Result<(&str, Option<Tape>), Error> {
    // A document over the size cap is refused as that, whatever its bytes.
    check_size(bytes)?;
    let source = utf8_source(bytes)?;
    parse_str_to_tape(source, duplicates).map(|tape| (source, tape))
}

/// [`parse_to_tape`] for a document already known to be UTF-8.
///
/// # Errors
///
/// The error [`validate`] reports, apart from an encoding one, or a repeated
/// key with its position.
pub fn parse_str_to_tape(source: &str, duplicates: DuplicateKeys) -> Result<Option<Tape>, Error> {
    check_size(source.as_bytes())?;
    if source.len() > TAPE_MAX_LEN {
        validate_source_with(source, None, duplicates)?;
        return Ok(None);
    }
    let mut tape = tape_of(source)?;
    if duplicates == DuplicateKeys::Error {
        tape.order = KeyOrder::of(source, &tape);
        // Without an order some key repeats, and the error names the first.
        if tape.order.is_none()
            && let Some((key, at)) = tape_duplicate_key(source, &tape)
        {
            let mut parser = Parser::new(source);
            parser.cursor = at;
            return Err(parser.error(format!("duplicate key `{key}`")));
        }
    }
    Ok(Some(tape))
}

/// [`validate_to_tape`] for a document already known to be UTF-8: its tape,
/// or `None`, without validating it, for a document longer than
/// [`TAPE_MAX_LEN`], which the caller reads another way.
///
/// # Errors
///
/// The error [`validate`] reports, apart from an encoding one.
pub fn validate_str_to_tape(source: &str) -> Result<Option<Tape>, Error> {
    check_size(source.as_bytes())?;
    if source.len() > TAPE_MAX_LEN {
        return Ok(None);
    }
    tape_of(source).map(Some)
}

/// The tape of `source`, which fits one. The loop in [`walk`] reads a
/// well-formed document; one it stops short in is read again by the checking
/// walk, which reports the error at the byte that makes it.
fn tape_of(source: &str) -> Result<Tape, Error> {
    // Sized once from a bound neither walk exceeds: growing a tape copies
    // every node it holds while the old block is still live.
    let capacity = tape_bound(source.as_bytes());
    match walk::tape(source, max_depth(), capacity) {
        Some(tape) => Ok(tape),
        None => checked_tape(source, capacity),
    }
}

/// The tape the checking walk reads `source` into.
fn checked_tape(source: &str, capacity: usize) -> Result<Tape, Error> {
    let mut parser = Parser::new(source);
    parser.build = false;
    parser.tape = Some(Tape {
        nodes: Vec::with_capacity(capacity),
        objects: Vec::new(),
        arrays: Vec::new(),
        order: None,
    });
    parser.skip_whitespace();
    parser.check_value()?;
    parser.skip_whitespace();
    if parser.cursor < parser.bytes.len() {
        return Err(parser.error("trailing input"));
    }
    Ok(parser.tape.unwrap_or_default())
}

/// The most slots a [`Tape`] of `bytes` holds: every value and key but the
/// root follows a `[`, `{`, `,`, or `:`, and each takes at most two slots.
/// Counting those bytes inside strings too only raises the bound.
fn tape_bound(bytes: &[u8]) -> usize {
    // A byte-wide count per chunk keeps the scan vectorized.
    let separators: usize = bytes
        .chunks(usize::from(u8::MAX))
        .map(|chunk| {
            let n = chunk.iter().fold(0u8, |n, &b| {
                n + u8::from(matches!(b, b'[' | b'{' | b',' | b':'))
            });
            usize::from(n)
        })
        .sum();
    2 * (separators + 1)
}

/// The text of a string a [`Tape`] read, `raw` being its span inside the
/// quotes, with its escapes resolved.
#[must_use]
pub fn unescape_string(raw: &str) -> String {
    unescape_checked(raw).unwrap_or_else(|| unescape_by_chars(raw))
}

/// The value of four hex digits at the start of `bytes`.
fn hex4(bytes: &[u8]) -> Option<u32> {
    let digits = bytes.first_chunk::<4>()?;
    digits.iter().try_fold(0, |value, &digit| {
        Some(value << 4 | char::from(digit).to_digit(16)?)
    })
}

/// [`unescape_string`] for a span spelled as a checked document spells one:
/// every escape is one JSON defines, with four hex digits after each `u`.
/// `None` for any other span.
fn unescape_checked(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut at = 0;
    while let Some(run) = bytes[at..].iter().position(|&b| b == b'\\') {
        // A backslash is ASCII, so it never falls inside a character.
        out.push_str(&raw[at..at + run]);
        at += run + 1;
        let resolved = match *bytes.get(at)? {
            b'n' => '\n',
            b't' => '\t',
            b'r' => '\r',
            b'b' => '\u{0008}',
            b'f' => '\u{000c}',
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'u' => {
                let cp = hex4(&bytes[at + 1..])?;
                at += 4;
                let scalar = if (0xD800..=0xDBFF).contains(&cp) {
                    if bytes.get(at + 1..at + 3)? != b"\\u" {
                        return None;
                    }
                    let lo = hex4(&bytes[at + 3..])?;
                    at += 6;
                    0x10000 + (((cp - 0xD800) << 10) | (lo.wrapping_sub(0xDC00) & 0x3FF))
                } else {
                    cp
                };
                char::from_u32(scalar).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            _ => return None,
        };
        out.push(resolved);
        at += 1;
    }
    out.push_str(&raw[at..]);
    Some(out)
}

/// [`unescape_string`] read a character at a time, for any span.
fn unescape_by_chars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let resolved = match chars.next() {
            Some('n') => '\n',
            Some('t') => '\t',
            Some('r') => '\r',
            Some('b') => '\u{0008}',
            Some('f') => '\u{000c}',
            Some('u') => {
                let hex4 = |chars: &mut std::str::Chars<'_>| {
                    let digits: String = chars.by_ref().take(4).collect();
                    u32::from_str_radix(&digits, 16).unwrap_or(0)
                };
                let cp = hex4(&mut chars);
                let scalar = if (0xD800..=0xDBFF).contains(&cp) {
                    chars.next();
                    chars.next();
                    let lo = hex4(&mut chars);
                    0x10000 + (((cp - 0xD800) << 10) | (lo.wrapping_sub(0xDC00) & 0x3FF))
                } else {
                    cp
                };
                char::from_u32(scalar).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            Some(other) => other,
            None => break,
        };
        out.push(resolved);
    }
    out
}

pub(super) fn check_size(bytes: &[u8]) -> Result<(), Error> {
    let cap = max_size();
    if bytes.len() > cap {
        return Err(Error {
            message: format!("input exceeds max_size ({} > {cap})", bytes.len()),
            line: 1,
            column: 1,
        });
    }
    Ok(())
}

fn validate_with(
    bytes: &[u8],
    containers: Option<ContainerSpans>,
) -> Result<(&str, Option<ContainerSpans>), Error> {
    check_size(bytes)?;
    let source = utf8_source(bytes)?;
    validate_source(source, containers).map(|containers| (source, containers))
}

fn utf8_source(bytes: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(bytes).map_err(|error| {
        let prefix = &bytes[..error.valid_up_to()];
        let line = prefix.split(|b| *b == b'\n').count();
        let column = prefix.iter().rev().take_while(|b| **b != b'\n').count() + 1;
        Error {
            message: "invalid UTF-8".to_string(),
            line: u32::try_from(line).unwrap_or(u32::MAX),
            column: u32::try_from(column).unwrap_or(u32::MAX),
        }
    })
}

fn validate_source(
    source: &str,
    containers: Option<ContainerSpans>,
) -> Result<Option<ContainerSpans>, Error> {
    validate_source_with(source, containers, DuplicateKeys::UseLast)
}

/// [`validate_source`], refusing a repeated key when `duplicates` is
/// [`DuplicateKeys::Error`].
fn validate_source_with(
    source: &str,
    containers: Option<ContainerSpans>,
    duplicates: DuplicateKeys,
) -> Result<Option<ContainerSpans>, Error> {
    let mut parser = Parser::new(source);
    parser.build = false;
    parser.duplicates = duplicates;
    parser.containers = containers;
    parser.skip_whitespace();
    parser.check_value()?;
    parser.skip_whitespace();
    if parser.cursor < parser.bytes.len() {
        return Err(parser.error("trailing input"));
    }
    Ok(parser.containers)
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    cursor: usize,
    depth: usize,
    max_depth: usize,
    /// Whether the parse keeps what it reads; [`validate`] walks the same
    /// grammar and keeps nothing.
    build: bool,
    /// When set, every object and array the walk reads, as its opening
    /// offset and the offset just past its close, in document order.
    containers: Option<ContainerSpans>,
    /// When set, every value the walk reads, in document order.
    tape: Option<Tape>,
    /// Whether the string the walk read last held an escape.
    escaped: bool,
    /// What a key an object repeats reads as, when the walk builds.
    duplicates: DuplicateKeys,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            text: source,
            bytes: source.as_bytes(),
            cursor: 0,
            depth: 0,
            max_depth: max_depth(),
            build: true,
            containers: None,
            tape: None,
            escaped: false,
            duplicates: DuplicateKeys::Error,
        }
    }

    fn enter(&mut self) -> Result<(), Error> {
        if self.depth >= self.max_depth {
            return Err(self.error(format!(
                "nesting depth exceeds max_depth ({})",
                self.max_depth
            )));
        }
        self.depth += 1;
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    /// Records the container opening at the cursor, answering its slot.
    fn open_container(&mut self) -> Option<usize> {
        let containers = self.containers.as_mut()?;
        containers.push((self.cursor, self.cursor));
        Some(containers.len() - 1)
    }

    /// Records where the container in `slot` ended: just before the cursor.
    fn close_container(&mut self, slot: Option<usize>) {
        if let (Some(slot), Some(containers)) = (slot, self.containers.as_mut()) {
            containers[slot].1 = self.cursor;
        }
    }

    /// An error at the cursor. The position is derived from the bytes read so
    /// far only when one is reported, so reading a document costs nothing for
    /// it: the line counts newlines, the column bytes since the last one.
    fn error(&self, message: impl Into<String>) -> Error {
        let read = &self.bytes[..self.cursor.min(self.bytes.len())];
        let line = read.split(|b| *b == b'\n').count();
        let column = read.iter().rev().take_while(|b| **b != b'\n').count() + 1;
        Error {
            message: message.into(),
            line: u32::try_from(line).unwrap_or(u32::MAX),
            column: u32::try_from(column).unwrap_or(u32::MAX),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.cursor).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.cursor += 1;
        Some(b)
    }

    fn skip_whitespace(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self) -> Result<Value, Error> {
        self.skip_whitespace();
        let start = self.cursor;
        match self
            .peek()
            .ok_or_else(|| self.error("unexpected end of input"))?
        {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => {
                let text = self.parse_string()?;
                self.record_string(start);
                Ok(Value::String(text))
            }
            b't' | b'f' => {
                let value = self.parse_bool()?;
                let kind = if value == Value::Bool(true) {
                    TapeKind::True
                } else {
                    TapeKind::False
                };
                self.record(kind, start, 0);
                Ok(value)
            }
            b'n' => {
                let value = self.parse_null()?;
                self.record(TapeKind::Null, start, 0);
                Ok(value)
            }
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(self.error(format!("unexpected byte {other:#x}"))),
        }
    }

    /// Records a value that ends at the cursor, when the walk keeps a tape,
    /// answering its index.
    #[inline]
    fn record(&mut self, kind: TapeKind, start: usize, word: u64) -> Option<usize> {
        let end = self.cursor;
        let tape = self.tape.as_mut()?;
        let index = tape.nodes.len();
        match kind {
            TapeKind::Object => tape.objects.push(index as u32),
            TapeKind::Array => tape.arrays.push(index as u32),
            _ => {}
        }
        // `validate_to_tape` keeps a tape only for a document whose offsets
        // and lengths fit a node.
        tape.nodes
            .push(TapeNode::new(kind, start as u32, (end - start) as u32));
        if kind.has_word() {
            tape.nodes.push(TapeNode::from_word(word));
        }
        Some(index)
    }

    /// Records the string just read, which opened at `start`.
    fn record_string(&mut self, start: usize) {
        let kind = if self.escaped {
            TapeKind::StrEscaped
        } else {
            TapeKind::Str
        };
        self.record(kind, start, 0);
    }

    /// Closes the container recorded at `slot`, which holds `count` members
    /// or elements and ends at the cursor.
    fn close_recorded(&mut self, slot: Option<usize>, count: u32) {
        let end = self.cursor as u32;
        if let (Some(slot), Some(tape)) = (slot, self.tape.as_mut()) {
            let extent = tape.nodes.len() as u64;
            let node = tape.nodes[slot];
            tape.nodes[slot] = TapeNode::new(node.kind(), node.start, end - node.start);
            tape.nodes[slot + 1] = TapeNode::from_word(extent | (u64::from(count) << 32));
        }
    }

    /// Checks the value at the cursor against the grammar and steps past it,
    /// with every error, container record, and tape node
    /// [`Self::parse_value`] makes, keeping no value. A walk that only
    /// validates, or only reads a tape, has no value to hand back, so it does
    /// not build one at every step.
    fn check_value(&mut self) -> Result<(), Error> {
        debug_assert!(!self.build);
        self.skip_whitespace();
        let start = self.cursor;
        match self
            .peek()
            .ok_or_else(|| self.error("unexpected end of input"))?
        {
            b'{' => self.check_object(),
            b'[' => self.check_array(),
            b'"' => {
                self.parse_string()?;
                self.record_string(start);
                Ok(())
            }
            b't' | b'f' => {
                let kind = if self.parse_bool()? == Value::Bool(true) {
                    TapeKind::True
                } else {
                    TapeKind::False
                };
                self.record(kind, start, 0);
                Ok(())
            }
            b'n' => {
                self.parse_null()?;
                self.record(TapeKind::Null, start, 0);
                Ok(())
            }
            b'-' | b'0'..=b'9' => self.parse_number().map(drop),
            other => Err(self.error(format!("unexpected byte {other:#x}"))),
        }
    }

    fn check_object(&mut self) -> Result<(), Error> {
        self.enter()?;
        let recorded = self.open_container();
        let slot = self.record(TapeKind::Object, self.cursor, 0);
        self.bump();
        let mut count = 0u32;
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.bump();
            self.close_container(recorded);
            self.close_recorded(slot, count);
            self.leave();
            return Ok(());
        }
        loop {
            self.skip_whitespace();
            let key_start = self.cursor;
            self.parse_string()?;
            self.record_string(key_start);
            self.skip_whitespace();
            if self.bump() != Some(b':') {
                return Err(self.error("expected `:`"));
            }
            self.check_value()?;
            count += 1;
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => {}
                Some(b'}') => {
                    self.close_container(recorded);
                    self.close_recorded(slot, count);
                    self.leave();
                    return Ok(());
                }
                _ => return Err(self.error("expected `,` or `}` in object")),
            }
        }
    }

    fn check_array(&mut self) -> Result<(), Error> {
        self.enter()?;
        let recorded = self.open_container();
        let slot = self.record(TapeKind::Array, self.cursor, 0);
        self.bump();
        let mut count = 0u32;
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.bump();
            self.close_container(recorded);
            self.close_recorded(slot, count);
            self.leave();
            return Ok(());
        }
        loop {
            self.check_value()?;
            count += 1;
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => {}
                Some(b']') => {
                    self.close_container(recorded);
                    self.close_recorded(slot, count);
                    self.leave();
                    return Ok(());
                }
                _ => return Err(self.error("expected `,` or `]` in array")),
            }
        }
    }

    fn parse_object(&mut self) -> Result<Value, Error> {
        self.enter()?;
        let recorded = self.open_container();
        let slot = self.record(TapeKind::Object, self.cursor, 0);
        self.bump();
        let mut map = BTreeMap::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut count = 0u32;
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.bump();
            self.close_container(recorded);
            self.close_recorded(slot, count);
            self.leave();
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_whitespace();
            let key_start = self.cursor;
            let key = self.parse_string()?;
            self.record_string(key_start);
            self.skip_whitespace();
            if self.bump() != Some(b':') {
                return Err(self.error("expected `:`"));
            }
            let key_end = self.cursor;
            if !self.build && self.duplicates == DuplicateKeys::Error && !seen.insert(key.clone()) {
                self.cursor = key_start;
                let error = self.error(format!("duplicate key `{key}`"));
                self.cursor = key_end;
                return Err(error);
            }
            let value = self.parse_value()?;
            if self.build {
                match self.duplicates {
                    DuplicateKeys::UseLast => {
                        map.insert(key, value);
                    }
                    DuplicateKeys::UseFirst => {
                        map.entry(key).or_insert(value);
                    }
                    DuplicateKeys::Error => {
                        if map.contains_key(&key) {
                            self.cursor = key_start;
                            let error = self.error(format!("duplicate key `{key}`"));
                            self.cursor = key_end;
                            return Err(error);
                        }
                        map.insert(key, value);
                    }
                }
            }
            count += 1;
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => {}
                Some(b'}') => {
                    self.close_container(recorded);
                    self.close_recorded(slot, count);
                    self.leave();
                    return Ok(Value::Object(map));
                }
                _ => return Err(self.error("expected `,` or `}` in object")),
            }
        }
    }

    fn parse_array(&mut self) -> Result<Value, Error> {
        self.enter()?;
        let recorded = self.open_container();
        let slot = self.record(TapeKind::Array, self.cursor, 0);
        self.bump();
        let mut out = Vec::new();
        let mut count = 0u32;
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.bump();
            self.close_container(recorded);
            self.close_recorded(slot, count);
            self.leave();
            return Ok(Value::Array(out));
        }
        loop {
            let value = self.parse_value()?;
            if self.build {
                out.push(value);
            }
            count += 1;
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => {}
                Some(b']') => {
                    self.close_container(recorded);
                    self.close_recorded(slot, count);
                    self.leave();
                    return Ok(Value::Array(out));
                }
                _ => return Err(self.error("expected `,` or `]` in array")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, Error> {
        self.skip_whitespace();
        if self.bump() != Some(b'"') {
            return Err(self.error("expected string"));
        }
        self.escaped = false;
        let mut out = String::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err(self.error("unterminated string"));
            };
            match byte {
                b'"' => {
                    self.bump();
                    return Ok(out);
                }
                b'\\' => {
                    self.bump();
                    self.escaped = true;
                    let Some(escape) = self.bump() else {
                        return Err(self.error("unterminated escape"));
                    };
                    match escape {
                        b'"' => self.put(&mut out, '"'),
                        b'\\' => self.put(&mut out, '\\'),
                        b'/' => self.put(&mut out, '/'),
                        b'n' => self.put(&mut out, '\n'),
                        b't' => self.put(&mut out, '\t'),
                        b'r' => self.put(&mut out, '\r'),
                        b'b' => self.put(&mut out, '\u{0008}'),
                        b'f' => self.put(&mut out, '\u{000c}'),
                        b'u' => {
                            let cp = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&cp) {
                                if self.bump() != Some(b'\\') || self.bump() != Some(b'u') {
                                    return Err(self.error("expected low surrogate after high"));
                                }
                                let lo = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&lo) {
                                    return Err(self.error("invalid low surrogate"));
                                }
                                let scalar = 0x10000 + (((cp - 0xD800) << 10) | (lo - 0xDC00));
                                match char::from_u32(scalar) {
                                    Some(c) => self.put(&mut out, c),
                                    None => return Err(self.error("invalid surrogate pair")),
                                }
                            } else if (0xDC00..=0xDFFF).contains(&cp) {
                                return Err(self.error("unpaired low surrogate"));
                            } else {
                                match char::from_u32(cp) {
                                    Some(c) => self.put(&mut out, c),
                                    None => return Err(self.error("invalid unicode escape")),
                                }
                            }
                        }
                        other => return Err(self.error(format!("unknown escape {other:#x}"))),
                    }
                }
                byte if byte < 0x20 => {
                    return Err(self.error("control character in string"));
                }
                _ => {
                    // A run of plain bytes up to the next quote, escape, or
                    // control byte. The source is a `str` and those three are
                    // ASCII, so the run ends on a character boundary.
                    let start = self.cursor;
                    self.cursor = scan::find(
                        self.bytes,
                        start,
                        |w| scan::equal(w, b'"') | scan::equal(w, b'\\') | scan::below(w, 0x20),
                        |b| matches!(b, b'"' | b'\\') || b < 0x20,
                    );
                    if self.build {
                        out.push_str(&self.text[start..self.cursor]);
                    }
                }
            }
        }
    }

    /// Appends `c` to a string being read, when the parse keeps it.
    fn put(&self, out: &mut String, c: char) {
        if self.build {
            out.push(c);
        }
    }

    fn parse_hex4(&mut self) -> Result<u32, Error> {
        let mut acc: u32 = 0;
        for _ in 0..4 {
            let b = self
                .bump()
                .ok_or_else(|| self.error("truncated unicode escape"))?;
            let digit = match b {
                b'0'..=b'9' => u32::from(b - b'0'),
                b'a'..=b'f' => u32::from(b - b'a') + 10,
                b'A'..=b'F' => u32::from(b - b'A') + 10,
                _ => return Err(self.error("invalid hex digit in unicode escape")),
            };
            acc = (acc << 4) | digit;
        }
        Ok(acc)
    }

    fn parse_bool(&mut self) -> Result<Value, Error> {
        if self.bytes[self.cursor..].starts_with(b"true") {
            for _ in 0..4 {
                self.bump();
            }
            Ok(Value::Bool(true))
        } else if self.bytes[self.cursor..].starts_with(b"false") {
            for _ in 0..5 {
                self.bump();
            }
            Ok(Value::Bool(false))
        } else {
            Err(self.error("expected `true` or `false`"))
        }
    }

    fn parse_null(&mut self) -> Result<Value, Error> {
        if self.bytes[self.cursor..].starts_with(b"null") {
            for _ in 0..4 {
                self.bump();
            }
            Ok(Value::Null)
        } else {
            Err(self.error("expected `null`"))
        }
    }

    fn parse_number(&mut self) -> Result<Value, Error> {
        // RFC 8259: `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`.
        let start = self.cursor;
        if self.peek() == Some(b'-') {
            self.bump();
        }
        match self.peek() {
            Some(b'0') => {
                self.bump();
            }
            Some(b'1'..=b'9') => self.bump_digits(),
            _ => return Err(self.error("invalid number: expected a digit")),
        }
        if self.peek() == Some(b'.') {
            self.bump();
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("invalid number: expected a digit after `.`"));
            }
            self.bump_digits();
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.bump();
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.bump();
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("invalid number: expected a digit in the exponent"));
            }
            self.bump_digits();
        }
        if !self.build && self.tape.is_none() {
            // A number without an exponent and with at most 308 digits before
            // its point is below `f64::MAX`, so a validating walk has nothing
            // more to check in it.
            let token = &self.bytes[start..self.cursor];
            let has_exponent = token.iter().any(|b| matches!(b, b'e' | b'E'));
            let whole_digits = token
                .iter()
                .filter(|b| **b != b'-')
                .take_while(|b| **b != b'.')
                .count();
            if !has_exponent && whole_digits <= 308 {
                return Ok(Value::Null);
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.cursor])
            .map_err(|_| self.error("invalid UTF-8 in number"))?;
        // Integer-form tokens that fit `i64` are kept as `Int` so large
        // integers round-trip exactly and render without a trailing `.0`
        // (matching serde_json's number handling on the compiled tier).
        // An integer above `i64::MAX` that fits `u64` stays exact as `Uint`.
        // Anything with a fractional part or exponent - or too large for
        // `u64` - falls back to `f64`.
        let value = self.number_value(text)?;
        let (kind, word) = match value {
            Value::Int(n) => (TapeKind::Int, n as u64),
            Value::Uint(n) => (TapeKind::Uint, n),
            Value::Number(n) => (TapeKind::Float, n.to_bits()),
            _ => (TapeKind::Null, 0),
        };
        self.record(kind, start, word);
        Ok(value)
    }

    /// The value of the number token `text`.
    fn number_value(&self, text: &str) -> Result<Value, Error> {
        let is_float = text.bytes().any(|b| matches!(b, b'.' | b'e' | b'E'));
        if !is_float {
            if let Ok(n) = text.parse::<i64>() {
                return Ok(Value::Int(n));
            }
            if let Ok(n) = text.parse::<u64>() {
                return Ok(Value::Uint(n));
            }
        }
        // A number too large for an `f64` is rejected rather than read as an
        // infinity no JSON document can spell back.
        match text.parse::<f64>() {
            Ok(value) if value.is_finite() => Ok(Value::Number(value)),
            Ok(_) => Err(self.error(format!("number out of range {text:?}"))),
            Err(_) => Err(self.error(format!("invalid number {text:?}"))),
        }
    }
}

impl Parser<'_> {
    /// Consumes a run of ASCII digits.
    fn bump_digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.bump();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn escapes_resolve_the_same_read_by_bytes_or_by_characters() {
        for raw in [
            r"plain",
            r"a\nb\tc\rd\be\ff",
            r#"q\"uote \\ slash \/"#,
            r"\u0041rena \u00e9 \u0395\u03bb",
            r"\ud83d\ude80 and \ud83d\udc4d\ud83c\udffd",
            r"\u0000 \u001f \u2028",
            "Z\u{fc}rich \u{1f680} \\u00fc",
            r"lone \ud83d tail",
            r"\ud83d\u0041",
            r"short \u12",
            r"bad \uZZZZ",
            r"odd \q",
            "ends \\",
            "",
        ] {
            let by_chars = super::unescape_by_chars(raw);
            assert_eq!(super::unescape_string(raw), by_chars, "{raw}");
            if let Some(checked) = super::unescape_checked(raw) {
                assert_eq!(checked, by_chars, "{raw}");
            }
        }
        assert_eq!(
            super::unescape_checked(r"\u0041rena").as_deref(),
            Some("Arena")
        );
    }

    use super::{
        DuplicateKeys, TapeKind, Value, integral_i64, integral_u64, parse, parse_to_tape,
        parse_with, tape_bound, validate_to_tape,
    };

    #[test]
    fn a_repeated_key_is_refused_by_default_and_named_with_its_position() {
        let text = r#"{"a": 1, "b": {"k": 1, "k": 2}}"#;
        let error = parse(text).unwrap_err();
        assert_eq!(error.to_string(), "duplicate key `k` at 1:24");
        let error = parse_to_tape(text.as_bytes(), DuplicateKeys::Error).unwrap_err();
        assert_eq!(error.to_string(), "duplicate key `k` at 1:24");
        assert!(parse_to_tape(text.as_bytes(), DuplicateKeys::UseLast).is_ok());
    }

    #[test]
    fn the_tape_names_the_repeated_key_the_parser_names() {
        let mut long = String::new();
        for i in 0..20 {
            long.push_str(&format!("\"key{i:02}\": {i}, "));
        }
        for text in [
            r#"{"abcdefghij": 1, "abcdefghik": 2}"#,
            r#"{"abcdefghij": 1, "abcdefghij": 2}"#,
            r#"{"abcdefgh": 1, "abcdefghi": 2, "abcdefgh": 3}"#,
            r#"{"a": 1, "\u0061": 2}"#,
            r#"{"ab": 1, "a\u0062": 2, "x": 3}"#,
            r#"{"x\n": 1, "x\u000a": 2}"#,
            r#"{"": 1, "": 2}"#,
            r#"{"b":1,"a":2}"#,
            r#"{"a":1,"a":2}"#,
            r#"{"abcdef":1,"abcdef":2}"#,
            r#"{"abcdefg": 1, "abcdefh": 2, "abcdefg": 3}"#,
            r#"{"q": {"z": 1, "z": 2}, "q": 3}"#,
            &format!("{{{long}\"key07\": 0}}"),
            &format!("{{{long}\"key20\": 0}}"),
        ] {
            let tape = parse_to_tape(text.as_bytes(), DuplicateKeys::UseLast);
            let (source, Some(tape)) = tape.unwrap() else {
                panic!("no tape for {text}");
            };
            let expected = parse(text).err().map(|error| error.to_string());
            let found = super::tape_duplicate_key(source, &tape).map(|(key, at)| {
                let mut parser = super::Parser::new(source);
                parser.cursor = at;
                parser.error(format!("duplicate key `{key}`")).to_string()
            });
            assert_eq!(found, expected, "{text}");
        }
    }

    #[test]
    fn a_repeated_key_keeps_the_value_the_policy_names() {
        let text = r#"{"a": 1, "a": 2}"#;
        let first = parse_with(text, DuplicateKeys::UseFirst).unwrap();
        let last = parse_with(text, DuplicateKeys::UseLast).unwrap();
        let member = |value: &Value| match value {
            Value::Object(members) => members.get("a").cloned(),
            _ => None,
        };
        assert_eq!(member(&first), Some(Value::Int(1)));
        assert_eq!(member(&last), Some(Value::Int(2)));
    }

    #[test]
    fn keys_equal_after_unescaping_are_one_key() {
        assert!(parse(r#"{"a": 1, "\u0061": 2}"#).is_err());
        assert!(parse_to_tape(br#"{"a": 1, "\u0061": 2}"#, DuplicateKeys::Error).is_err());
    }

    #[test]
    fn integral_conversions_exclude_the_power_of_two_past_each_range() {
        assert_eq!(integral_i64(9_223_372_036_854_775_808.0), None);
        assert_eq!(integral_i64(-9_223_372_036_854_775_808.0), Some(i64::MIN));
        assert_eq!(
            integral_i64(9_223_372_036_854_774_784.0),
            Some(9_223_372_036_854_774_784)
        );
        assert_eq!(integral_i64(1.5), None);
        assert_eq!(integral_u64(18_446_744_073_709_551_616.0), None);
        assert_eq!(integral_u64(-1.0), None);
        assert_eq!(integral_u64(3.0), Some(3));
    }

    #[test]
    fn strings_read_across_whole_words_of_plain_text() {
        let text = r#"["plain text longer than a word", "caf\u00e9 \u00e9t\u00e9 \ud83d\ude00 and \"quotes\"", "multibyte été 😀 run"]"#;
        let Ok(Value::Array(items)) = parse(text) else {
            panic!("a document of strings parses");
        };
        let strings: Vec<_> = items
            .iter()
            .map(|v| match v {
                Value::String(s) => s.as_str(),
                other => panic!("a string, not {other:?}"),
            })
            .collect();
        assert_eq!(
            strings,
            [
                "plain text longer than a word",
                "caf\u{e9} \u{e9}t\u{e9} \u{1f600} and \"quotes\"",
                "multibyte \u{e9}t\u{e9} \u{1f600} run"
            ]
        );
        assert!(parse("[\"a long run of text then a\ttab\"]").is_err());
    }

    #[test]
    fn a_tape_fits_the_capacity_it_starts_with() {
        for text in [
            "7",
            "[1,2,3,-4.5e6,18446744073709551615]",
            r#"{"a":{"b":[[],{},[{}]]},"c":"x,y:[{"}"#,
            r#"[ { "k" : 1 } , [ 2 , { } ] , "s" ]"#,
            r#""only a string with , and : inside""#,
        ] {
            let (_, tape) = validate_to_tape(text.as_bytes()).unwrap();
            let tape = tape.unwrap();
            assert!(tape.nodes.len() <= tape_bound(text.as_bytes()), "{text}");
            assert_eq!(tape.nodes.capacity(), tape_bound(text.as_bytes()), "{text}");
        }
    }

    #[test]
    fn a_container_extent_skips_every_word_slot_it_holds() {
        let text = r#"[{"n":1,"f":2.5},"s",[]]"#;
        let (_, tape) = validate_to_tape(text.as_bytes()).unwrap();
        let tape = tape.unwrap();
        assert_eq!(tape.extent(0), tape.nodes.len() as u32);
        assert_eq!(tape.count(0), 3);
        let object = 2;
        assert_eq!(tape.node(object).kind(), TapeKind::Object);
        let string = tape.extent(object);
        assert_eq!(tape.node(string).kind(), TapeKind::Str);
        assert_eq!(tape.node(string + 1).kind(), TapeKind::Array);
        assert_eq!(tape.count(string + 1), 0);
        assert_eq!(tape.node(object + 6).kind(), TapeKind::Float);
        assert_eq!(f64::from_bits(tape.word(object + 6)), 2.5);
    }
}
