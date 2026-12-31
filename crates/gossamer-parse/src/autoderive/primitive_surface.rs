//! The method surface of `char` and the integer types, written in Gossamer.
//!
//! Each method is ordinary Gossamer source over operations every tier already
//! implements (`std::unicode`, wrapping arithmetic, comparisons), so it
//! compiles to the same code on the bytecode VM, the JIT, and a native build
//! from one definition. A method is injected only when the program names it,
//! as an `impl` block for each type that declares it, and never when the
//! program's own `impl` for that type already defines the name.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use gossamer_ast::ImplItem;
use gossamer_lex::{Keyword, Lexer, Punct, SourceMap, Token, TokenKind};

/// The types a method is declared for.
#[derive(Clone, Copy)]
enum Receivers {
    Char,
    /// `u8`, whose ASCII tests mirror `char`'s.
    Byte,
    Signed,
    Unsigned,
    Integers,
    /// The integers a machine word holds.
    WordIntegers,
    /// `i128` and `u128`.
    WideIntegers,
    Floats,
    /// The totally ordered scalars and `String`.
    Ordered,
    /// `Vec<T>`, declared once for every element type.
    Vector,
}

impl Receivers {
    fn types(self) -> &'static [&'static str] {
        const SIGNED: &[&str] = &["i8", "i16", "i32", "i64", "i128", "isize"];
        const UNSIGNED: &[&str] = &["u8", "u16", "u32", "u64", "u128", "usize"];
        const INTEGERS: &[&str] = &[
            "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize",
        ];
        match self {
            Self::Char => &["char"],
            Self::Byte => &["u8"],
            Self::Signed => SIGNED,
            Self::Unsigned => UNSIGNED,
            Self::Integers => INTEGERS,
            Self::WordIntegers => &[
                "i8", "i16", "i32", "i64", "isize", "u8", "u16", "u32", "u64", "usize",
            ],
            Self::WideIntegers => &["i128", "u128"],
            Self::Floats => &["f64", "f32"],
            Self::Ordered => &[
                "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128",
                "usize", "char", "String",
            ],
            Self::Vector => &["Vec"],
        }
    }
}

/// One method: the types it is declared for, the methods of the same type
/// its body calls, and its source, where `T` names the receiver type and
/// `U` the unsigned type of the same width.
struct Method {
    name: &'static str,
    receivers: Receivers,
    needs: &'static [&'static str],
    source: &'static str,
}

const fn method(
    name: &'static str,
    receivers: Receivers,
    needs: &'static [&'static str],
    source: &'static str,
) -> Method {
    Method {
        name,
        receivers,
        needs,
        source,
    }
}

/// The helper module the `char` methods reach `std::unicode` through: an
/// injected item cannot add a `use` to the program's own list.
const CHAR_HELPERS: &str = r"
mod __gos_prim_char {
    use std::unicode
    pub fn is_letter(c: char) -> bool { unicode::is_letter(c) }
    pub fn is_number(c: char) -> bool { unicode::is_number(c) }
    pub fn is_space(c: char) -> bool { unicode::is_space(c) }
    pub fn is_upper(c: char) -> bool { unicode::is_upper(c) }
    pub fn is_lower(c: char) -> bool { unicode::is_lower(c) }
    pub fn is_control(c: char) -> bool { unicode::is_control(c) }
    pub fn upper(c: char) -> String { unicode::to_upper_str(c.to_string()) }
    pub fn lower(c: char) -> String { unicode::to_lower_str(c.to_string()) }
}
";

const METHODS: &[Method] = &[
    // `char`: Unicode classification and conversion.
    method(
        "is_alphabetic",
        Receivers::Char,
        &[],
        "fn is_alphabetic(&self) -> bool { __gos_prim_char::is_letter(*self) }",
    ),
    method(
        "is_numeric",
        Receivers::Char,
        &[],
        "fn is_numeric(&self) -> bool { __gos_prim_char::is_number(*self) }",
    ),
    method(
        "is_alphanumeric",
        Receivers::Char,
        &[],
        "fn is_alphanumeric(&self) -> bool { __gos_prim_char::is_letter(*self) || __gos_prim_char::is_number(*self) }",
    ),
    method(
        "is_whitespace",
        Receivers::Char,
        &[],
        "fn is_whitespace(&self) -> bool { __gos_prim_char::is_space(*self) }",
    ),
    method(
        "is_uppercase",
        Receivers::Char,
        &[],
        "fn is_uppercase(&self) -> bool { __gos_prim_char::is_upper(*self) }",
    ),
    method(
        "is_lowercase",
        Receivers::Char,
        &[],
        "fn is_lowercase(&self) -> bool { __gos_prim_char::is_lower(*self) }",
    ),
    method(
        "is_control",
        Receivers::Char,
        &[],
        "fn is_control(&self) -> bool { __gos_prim_char::is_control(*self) }",
    ),
    method(
        "to_uppercase",
        Receivers::Char,
        &[],
        "fn to_uppercase(&self) -> String { __gos_prim_char::upper(*self) }",
    ),
    method(
        "to_lowercase",
        Receivers::Char,
        &[],
        "fn to_lowercase(&self) -> String { __gos_prim_char::lower(*self) }",
    ),
    method(
        "is_ascii",
        Receivers::Char,
        &[],
        "fn is_ascii(&self) -> bool { (*self as i64) < 128 }",
    ),
    method(
        "to_digit",
        Receivers::Char,
        &[],
        r"fn to_digit(&self, radix: i64) -> Option<i64> {
        let c = *self
        let d = if c >= '0' && c <= '9' {
            c as i64 - '0' as i64
        } else if c >= 'a' && c <= 'z' {
            c as i64 - 'a' as i64 + 10
        } else if c >= 'A' && c <= 'Z' {
            c as i64 - 'A' as i64 + 10
        } else {
            return None
        }
        if d < radix { Some(d) } else { None }
    }",
    ),
    method(
        "is_digit",
        Receivers::Char,
        &["to_digit"],
        "fn is_digit(&self, radix: i64) -> bool { self.to_digit(radix).is_some() }",
    ),
    method(
        "len_utf8",
        Receivers::Char,
        &[],
        r"fn len_utf8(&self) -> i64 {
        let n = *self as i64
        if n < 0x80 { 1 } else if n < 0x800 { 2 } else if n < 0x10000 { 3 } else { 4 }
    }",
    ),
    method(
        "len_utf16",
        Receivers::Char,
        &[],
        "fn len_utf16(&self) -> i64 { if (*self as i64) < 0x10000 { 1 } else { 2 } }",
    ),
    method(
        "from_digit",
        Receivers::Char,
        &[],
        r"fn from_digit(digit: i64, radix: i64) -> Option<char> {
        if radix < 2 || radix > 36 || digit < 0 || digit >= radix { return None }
        if digit < 10 {
            Some(('0' as u8 + digit as u8) as char)
        } else {
            Some(('a' as u8 + (digit - 10) as u8) as char)
        }
    }",
    ),
    method(
        "from_u32",
        Receivers::Char,
        &[],
        r"fn from_u32(code: i64) -> Option<char> {
        if code < 0 || code > 0x10FFFF || (code >= 0xD800 && code <= 0xDFFF) { return None }
        let mut bytes: Vec<u8> = #[]
        if code < 0x80 {
            bytes.push(code as u8)
        } else if code < 0x800 {
            bytes.push((0xC0 | (code >> 6)) as u8)
            bytes.push((0x80 | (code & 0x3F)) as u8)
        } else if code < 0x10000 {
            bytes.push((0xE0 | (code >> 12)) as u8)
            bytes.push((0x80 | ((code >> 6) & 0x3F)) as u8)
            bytes.push((0x80 | (code & 0x3F)) as u8)
        } else {
            bytes.push((0xF0 | (code >> 18)) as u8)
            bytes.push((0x80 | ((code >> 12) & 0x3F)) as u8)
            bytes.push((0x80 | ((code >> 6) & 0x3F)) as u8)
            bytes.push((0x80 | (code & 0x3F)) as u8)
        }
        let mut text = String::new()
        if text.push_utf8(bytes, 0, bytes.len()) { Some(text[0]) } else { None }
    }",
    ),
    // ASCII tests on `char` and `u8`, where `T` is the receiver.
    method(
        "is_ascii_digit",
        Receivers::Char,
        &[],
        "fn is_ascii_digit(&self) -> bool { *self >= '0' && *self <= '9' }",
    ),
    method(
        "is_ascii_digit",
        Receivers::Byte,
        &[],
        "fn is_ascii_digit(&self) -> bool { *self >= b'0' && *self <= b'9' }",
    ),
    method(
        "is_ascii_uppercase",
        Receivers::Char,
        &[],
        "fn is_ascii_uppercase(&self) -> bool { *self >= 'A' && *self <= 'Z' }",
    ),
    method(
        "is_ascii_uppercase",
        Receivers::Byte,
        &[],
        "fn is_ascii_uppercase(&self) -> bool { *self >= b'A' && *self <= b'Z' }",
    ),
    method(
        "is_ascii_lowercase",
        Receivers::Char,
        &[],
        "fn is_ascii_lowercase(&self) -> bool { *self >= 'a' && *self <= 'z' }",
    ),
    method(
        "is_ascii_lowercase",
        Receivers::Byte,
        &[],
        "fn is_ascii_lowercase(&self) -> bool { *self >= b'a' && *self <= b'z' }",
    ),
    method(
        "is_ascii_alphabetic",
        Receivers::Char,
        &["is_ascii_uppercase", "is_ascii_lowercase"],
        "fn is_ascii_alphabetic(&self) -> bool { self.is_ascii_uppercase() || self.is_ascii_lowercase() }",
    ),
    method(
        "is_ascii_alphabetic",
        Receivers::Byte,
        &["is_ascii_uppercase", "is_ascii_lowercase"],
        "fn is_ascii_alphabetic(&self) -> bool { self.is_ascii_uppercase() || self.is_ascii_lowercase() }",
    ),
    method(
        "is_ascii_alphanumeric",
        Receivers::Char,
        &["is_ascii_alphabetic", "is_ascii_digit"],
        "fn is_ascii_alphanumeric(&self) -> bool { self.is_ascii_alphabetic() || self.is_ascii_digit() }",
    ),
    method(
        "is_ascii_alphanumeric",
        Receivers::Byte,
        &["is_ascii_alphabetic", "is_ascii_digit"],
        "fn is_ascii_alphanumeric(&self) -> bool { self.is_ascii_alphabetic() || self.is_ascii_digit() }",
    ),
    method(
        "is_ascii_hexdigit",
        Receivers::Char,
        &["is_ascii_digit"],
        "fn is_ascii_hexdigit(&self) -> bool { self.is_ascii_digit() || (*self >= 'a' && *self <= 'f') || (*self >= 'A' && *self <= 'F') }",
    ),
    method(
        "is_ascii_hexdigit",
        Receivers::Byte,
        &["is_ascii_digit"],
        "fn is_ascii_hexdigit(&self) -> bool { self.is_ascii_digit() || (*self >= b'a' && *self <= b'f') || (*self >= b'A' && *self <= b'F') }",
    ),
    method(
        "is_ascii_whitespace",
        Receivers::Char,
        &[],
        "fn is_ascii_whitespace(&self) -> bool { *self == ' ' || *self == '\\t' || *self == '\\n' || *self == '\\r' || *self == '\\u{0C}' }",
    ),
    method(
        "is_ascii_whitespace",
        Receivers::Byte,
        &[],
        "fn is_ascii_whitespace(&self) -> bool { *self == b' ' || *self == b'\\t' || *self == b'\\n' || *self == b'\\r' || *self == 12 }",
    ),
    method(
        "is_ascii_punctuation",
        Receivers::Char,
        &[],
        "fn is_ascii_punctuation(&self) -> bool { let n = *self as i64; (n >= 33 && n <= 47) || (n >= 58 && n <= 64) || (n >= 91 && n <= 96) || (n >= 123 && n <= 126) }",
    ),
    method(
        "is_ascii_punctuation",
        Receivers::Byte,
        &[],
        "fn is_ascii_punctuation(&self) -> bool { let n = *self as i64; (n >= 33 && n <= 47) || (n >= 58 && n <= 64) || (n >= 91 && n <= 96) || (n >= 123 && n <= 126) }",
    ),
    method(
        "is_ascii_graphic",
        Receivers::Char,
        &[],
        "fn is_ascii_graphic(&self) -> bool { let n = *self as i64; n >= 33 && n <= 126 }",
    ),
    method(
        "is_ascii_graphic",
        Receivers::Byte,
        &[],
        "fn is_ascii_graphic(&self) -> bool { *self >= 33 && *self <= 126 }",
    ),
    method(
        "is_ascii_control",
        Receivers::Char,
        &[],
        "fn is_ascii_control(&self) -> bool { let n = *self as i64; n < 32 || n == 127 }",
    ),
    method(
        "is_ascii_control",
        Receivers::Byte,
        &[],
        "fn is_ascii_control(&self) -> bool { *self < 32 || *self == 127 }",
    ),
    method(
        "to_ascii_uppercase",
        Receivers::Char,
        &["is_ascii_lowercase"],
        "fn to_ascii_uppercase(&self) -> char { if self.is_ascii_lowercase() { (*self as u8 - 32) as char } else { *self } }",
    ),
    method(
        "to_ascii_uppercase",
        Receivers::Byte,
        &["is_ascii_lowercase"],
        "fn to_ascii_uppercase(&self) -> u8 { if self.is_ascii_lowercase() { *self - 32 } else { *self } }",
    ),
    method(
        "to_ascii_lowercase",
        Receivers::Char,
        &["is_ascii_uppercase"],
        "fn to_ascii_lowercase(&self) -> char { if self.is_ascii_uppercase() { (*self as u8 + 32) as char } else { *self } }",
    ),
    method(
        "to_ascii_lowercase",
        Receivers::Byte,
        &["is_ascii_uppercase"],
        "fn to_ascii_lowercase(&self) -> u8 { if self.is_ascii_uppercase() { *self + 32 } else { *self } }",
    ),
    method(
        "eq_ignore_ascii_case",
        Receivers::Char,
        &["to_ascii_lowercase"],
        "fn eq_ignore_ascii_case(&self, other: char) -> bool { self.to_ascii_lowercase() == other.to_ascii_lowercase() }",
    ),
    method(
        "eq_ignore_ascii_case",
        Receivers::Byte,
        &["to_ascii_lowercase"],
        "fn eq_ignore_ascii_case(&self, other: u8) -> bool { self.to_ascii_lowercase() == other.to_ascii_lowercase() }",
    ),
    // Integers: checked, saturating, and overflowing arithmetic. Plain
    // arithmetic reports an overflow, so the checked forms detect it on the
    // wrapped result instead of computing it.
    method(
        "checked_add",
        Receivers::Signed,
        &[],
        r"fn checked_add(&self, rhs: T) -> Option<T> {
        let r = *self +% rhs
        if (rhs > 0 && r < *self) || (rhs < 0 && r > *self) { None } else { Some(r) }
    }",
    ),
    method(
        "checked_add",
        Receivers::Unsigned,
        &[],
        "fn checked_add(&self, rhs: T) -> Option<T> { let r = *self +% rhs; if r < *self { None } else { Some(r) } }",
    ),
    method(
        "checked_sub",
        Receivers::Signed,
        &[],
        r"fn checked_sub(&self, rhs: T) -> Option<T> {
        let r = *self -% rhs
        if (rhs > 0 && r > *self) || (rhs < 0 && r < *self) { None } else { Some(r) }
    }",
    ),
    method(
        "checked_sub",
        Receivers::Unsigned,
        &[],
        "fn checked_sub(&self, rhs: T) -> Option<T> { if rhs > *self { None } else { Some(*self - rhs) } }",
    ),
    method(
        "checked_mul",
        Receivers::Signed,
        &[],
        r"fn checked_mul(&self, rhs: T) -> Option<T> {
        if *self == 0 || rhs == 0 { return Some(0) }
        if (*self == -1 && rhs == T::MIN) || (rhs == -1 && *self == T::MIN) { return None }
        let r = *self *% rhs
        if r / rhs != *self { None } else { Some(r) }
    }",
    ),
    method(
        "checked_mul",
        Receivers::Unsigned,
        &[],
        r"fn checked_mul(&self, rhs: T) -> Option<T> {
        if *self == 0 { return Some(0) }
        let r = *self *% rhs
        if r / *self != rhs { None } else { Some(r) }
    }",
    ),
    method(
        "checked_div",
        Receivers::Signed,
        &[],
        "fn checked_div(&self, rhs: T) -> Option<T> { if rhs == 0 || (*self == T::MIN && rhs == -1) { None } else { Some(*self / rhs) } }",
    ),
    method(
        "checked_div",
        Receivers::Unsigned,
        &[],
        "fn checked_div(&self, rhs: T) -> Option<T> { if rhs == 0 { None } else { Some(*self / rhs) } }",
    ),
    method(
        "checked_rem",
        Receivers::Signed,
        &[],
        "fn checked_rem(&self, rhs: T) -> Option<T> { if rhs == 0 || (*self == T::MIN && rhs == -1) { None } else { Some(*self % rhs) } }",
    ),
    method(
        "checked_rem",
        Receivers::Unsigned,
        &[],
        "fn checked_rem(&self, rhs: T) -> Option<T> { if rhs == 0 { None } else { Some(*self % rhs) } }",
    ),
    method(
        "checked_neg",
        Receivers::Signed,
        &[],
        "fn checked_neg(&self) -> Option<T> { if *self == T::MIN { None } else { Some(0 - *self) } }",
    ),
    method(
        "checked_abs",
        Receivers::Signed,
        &[],
        "fn checked_abs(&self) -> Option<T> { if *self == T::MIN { None } else if *self < 0 { Some(0 - *self) } else { Some(*self) } }",
    ),
    method(
        "checked_pow",
        Receivers::Integers,
        &["checked_mul"],
        r"fn checked_pow(&self, exp: i64) -> Option<T> {
        if exp < 0 { return None }
        let mut base = *self
        let mut e = exp
        let mut acc: T = 1
        while e > 0 {
            if e % 2 == 1 {
                acc = acc.checked_mul(base)?
            }
            e = e / 2
            if e > 0 {
                base = base.checked_mul(base)?
            }
        }
        Some(acc)
    }",
    ),
    // The saturating and overflowing forms test the wrapped result the way
    // the checked ones do, without building an `Option` to unwrap.
    method(
        "saturating_add",
        Receivers::Signed,
        &[],
        r"fn saturating_add(&self, rhs: T) -> T {
        let r = *self +% rhs
        if rhs > 0 && r < *self { T::MAX } else if rhs < 0 && r > *self { T::MIN } else { r }
    }",
    ),
    method(
        "saturating_add",
        Receivers::Unsigned,
        &[],
        "fn saturating_add(&self, rhs: T) -> T { let r = *self +% rhs; if r < *self { T::MAX } else { r } }",
    ),
    method(
        "saturating_sub",
        Receivers::Signed,
        &[],
        r"fn saturating_sub(&self, rhs: T) -> T {
        let r = *self -% rhs
        if rhs > 0 && r > *self { T::MIN } else if rhs < 0 && r < *self { T::MAX } else { r }
    }",
    ),
    method(
        "saturating_sub",
        Receivers::Unsigned,
        &[],
        "fn saturating_sub(&self, rhs: T) -> T { if rhs > *self { 0 } else { *self - rhs } }",
    ),
    method(
        "saturating_mul",
        Receivers::Signed,
        &[],
        r"fn saturating_mul(&self, rhs: T) -> T {
        let r = *self *% rhs
        let over = *self != 0 && rhs != 0 &&
            ((*self == -1 && rhs == T::MIN) || (rhs == -1 && *self == T::MIN) || r / rhs != *self)
        if !over { r } else if (*self < 0) != (rhs < 0) { T::MIN } else { T::MAX }
    }",
    ),
    method(
        "saturating_mul",
        Receivers::Unsigned,
        &[],
        "fn saturating_mul(&self, rhs: T) -> T { let r = *self *% rhs; if *self != 0 && r / *self != rhs { T::MAX } else { r } }",
    ),
    method(
        "saturating_pow",
        Receivers::Signed,
        &["checked_pow"],
        "fn saturating_pow(&self, exp: i64) -> T { match self.checked_pow(exp) { Some(r) => r, None => if *self < 0 && exp % 2 == 1 { T::MIN } else { T::MAX } } }",
    ),
    method(
        "saturating_pow",
        Receivers::Unsigned,
        &["checked_pow"],
        "fn saturating_pow(&self, exp: i64) -> T { self.checked_pow(exp).unwrap_or(T::MAX) }",
    ),
    method(
        "overflowing_add",
        Receivers::Signed,
        &[],
        r"fn overflowing_add(&self, rhs: T) -> (T, bool) {
        let r = *self +% rhs
        (r, (rhs > 0 && r < *self) || (rhs < 0 && r > *self))
    }",
    ),
    method(
        "overflowing_add",
        Receivers::Unsigned,
        &[],
        "fn overflowing_add(&self, rhs: T) -> (T, bool) { let r = *self +% rhs; (r, r < *self) }",
    ),
    method(
        "overflowing_sub",
        Receivers::Signed,
        &[],
        r"fn overflowing_sub(&self, rhs: T) -> (T, bool) {
        let r = *self -% rhs
        (r, (rhs > 0 && r > *self) || (rhs < 0 && r < *self))
    }",
    ),
    method(
        "overflowing_sub",
        Receivers::Unsigned,
        &[],
        "fn overflowing_sub(&self, rhs: T) -> (T, bool) { (*self -% rhs, rhs > *self) }",
    ),
    method(
        "overflowing_mul",
        Receivers::Signed,
        &[],
        r"fn overflowing_mul(&self, rhs: T) -> (T, bool) {
        let r = *self *% rhs
        (r, *self != 0 && rhs != 0 &&
            ((*self == -1 && rhs == T::MIN) || (rhs == -1 && *self == T::MIN) || r / rhs != *self))
    }",
    ),
    method(
        "overflowing_mul",
        Receivers::Unsigned,
        &[],
        "fn overflowing_mul(&self, rhs: T) -> (T, bool) { let r = *self *% rhs; (r, *self != 0 && r / *self != rhs) }",
    ),
    // Floats: the power spellings a Rust reader expects beside `pow`.
    method(
        "powf",
        Receivers::Floats,
        &[],
        "fn powf(&self, exp: T) -> T { self.pow(exp) }",
    ),
    method(
        "powi",
        Receivers::Floats,
        &[],
        "fn powi(&self, exp: i64) -> T { self.pow(exp as T) }",
    ),
    // IEEE 754 total order as a sign, for `sort_by`: -NaN < -inf < ... <
    // -0.0 < 0.0 < ... < inf < NaN. The bit pattern of a negative value has
    // every bit but the sign flipped, so the patterns compare as integers.
    // `f32` widens to `f64` exactly, NaN sign included.
    method(
        "total_cmp",
        Receivers::Floats,
        &[],
        r"fn total_cmp(&self, other: T) -> i64 {
            let mut a = (self as f64).to_bits() as% i64
            let mut b = (other as f64).to_bits() as% i64
            a = a ^ (((a >> 63) as% u64 >> 1) as% i64)
            b = b ^ (((b >> 63) as% u64 >> 1) as% i64)
            if a < b { -1 } else if a > b { 1 } else { 0 }
        }",
    ),
    // The order `impl Ord`'s `cmp` answers, as a sign, for the scalars and
    // `String` a hand-written `cmp` compares field by field. A difference
    // (`other.n - self.n`) overflows where this does not.
    method(
        "cmp",
        Receivers::Ordered,
        &[],
        r"fn cmp(&self, other: T) -> i64 {
            if *self < other { -1 } else if *self > other { 1 } else { 0 }
        }",
    ),
    // `Vec<T>`: a copy, as `to_vec` is of an array or a set, for the `Vec` a
    // range read (`xs[lo..hi]`) answers.
    method(
        "to_vec",
        Receivers::Vector,
        &[],
        r"fn to_vec(&self) -> Vec<T> {
        let copy = *self
        copy
    }",
    ),
    // `Vec<T>`: in-place filtering.
    method(
        "retain",
        Receivers::Vector,
        &[],
        r"fn retain(&mut self, keep: Fn(T) -> bool) {
        let kept = self.filter(keep)
        *self = kept
    }",
    ),
    // Integers: the rest of the numeric surface.
    method(
        "pow",
        Receivers::Integers,
        &[],
        r#"fn pow(&self, exp: i64) -> T {
        if exp < 0 { panic(format("negative exponent {exp} in an integer power")) }
        let mut base = *self
        let mut e = exp
        let mut acc: T = 1
        while e > 0 {
            if e % 2 == 1 {
                acc = acc * base
            }
            e = e / 2
            if e > 0 {
                base = base * base
            }
        }
        acc
    }"#,
    ),
    method(
        "rem_euclid",
        Receivers::Signed,
        &[],
        r"fn rem_euclid(&self, rhs: T) -> T {
        let r = *self % rhs
        if r < 0 { if rhs < 0 { r - rhs } else { r + rhs } } else { r }
    }",
    ),
    method(
        "rem_euclid",
        Receivers::Unsigned,
        &[],
        "fn rem_euclid(&self, rhs: T) -> T { *self % rhs }",
    ),
    method(
        "div_euclid",
        Receivers::Signed,
        &[],
        r"fn div_euclid(&self, rhs: T) -> T {
        let q = *self / rhs
        if *self % rhs < 0 { if rhs > 0 { q - 1 } else { q + 1 } } else { q }
    }",
    ),
    method(
        "div_euclid",
        Receivers::Unsigned,
        &[],
        "fn div_euclid(&self, rhs: T) -> T { *self / rhs }",
    ),
    method(
        "signum",
        Receivers::Signed,
        &[],
        "fn signum(&self) -> T { if *self > 0 { 1 } else if *self < 0 { -1 } else { 0 } }",
    ),
    method(
        "is_positive",
        Receivers::Signed,
        &[],
        "fn is_positive(&self) -> bool { *self > 0 }",
    ),
    method(
        "is_negative",
        Receivers::Signed,
        &[],
        "fn is_negative(&self) -> bool { *self < 0 }",
    ),
    method(
        "abs_diff",
        Receivers::Signed,
        &[],
        "fn abs_diff(&self, other: T) -> U { if *self > other { (*self as% U) -% (other as% U) } else { (other as% U) -% (*self as% U) } }",
    ),
    method(
        "abs_diff",
        Receivers::Unsigned,
        &[],
        "fn abs_diff(&self, other: T) -> T { if *self > other { *self - other } else { other - *self } }",
    ),
    method(
        "is_power_of_two",
        Receivers::Unsigned,
        &[],
        "fn is_power_of_two(&self) -> bool { *self != 0 && (*self & (*self - 1)) == 0 }",
    ),
    method(
        "next_power_of_two",
        Receivers::Unsigned,
        &[],
        r"fn next_power_of_two(&self) -> T {
        let mut p: T = 1
        while p < *self { p = p * 2 }
        p
    }",
    ),
    method(
        "isqrt",
        Receivers::Integers,
        &[],
        r#"fn isqrt(&self) -> T {
        if *self < 0 { panic("integer square root of a negative number") }
        if *self < 2 { return *self }
        let mut lo: T = 1
        let mut hi: T = *self
        while lo < hi {
            let mid = lo + (hi - lo + 1) / 2
            if mid <= *self / mid { lo = mid } else { hi = mid - 1 }
        }
        lo
    }"#,
    ),
    method(
        "count_ones",
        Receivers::WordIntegers,
        &[],
        "fn count_ones(&self) -> i64 { __gos_bits::count_ones((*self as% U) as u64) }",
    ),
    method(
        "count_ones",
        Receivers::WideIntegers,
        &[],
        r"fn count_ones(&self) -> i64 {
        let x = *self as% U
        __gos_bits::count_ones(x as% u64) + __gos_bits::count_ones((x >> 64) as u64)
    }",
    ),
    method(
        "count_zeros",
        Receivers::Integers,
        &["count_ones"],
        "fn count_zeros(&self) -> i64 { T::BITS as i64 - self.count_ones() }",
    ),
    method(
        "leading_zeros",
        Receivers::WordIntegers,
        &[],
        r"fn leading_zeros(&self) -> i64 {
        __gos_bits::leading_zeros((*self as% U) as u64) - (64 - T::BITS as i64)
    }",
    ),
    method(
        "leading_zeros",
        Receivers::WideIntegers,
        &[],
        r"fn leading_zeros(&self) -> i64 {
        let x = *self as% U
        let high = (x >> 64) as u64
        if high != 0 { __gos_bits::leading_zeros(high) } else { 64 + __gos_bits::leading_zeros(x as% u64) }
    }",
    ),
    method(
        "trailing_zeros",
        Receivers::WordIntegers,
        &[],
        r"fn trailing_zeros(&self) -> i64 {
        if *self == 0 { T::BITS as i64 } else { __gos_bits::trailing_zeros((*self as% U) as u64) }
    }",
    ),
    method(
        "trailing_zeros",
        Receivers::WideIntegers,
        &[],
        r"fn trailing_zeros(&self) -> i64 {
        let x = *self as% U
        let low = x as% u64
        if low != 0 { __gos_bits::trailing_zeros(low) } else { 64 + __gos_bits::trailing_zeros((x >> 64) as u64) }
    }",
    ),
];

/// The renderers a `{:+}` and a `{:e}` placeholder call. A sign is added to a
/// number that does not already carry one; scientific notation is read off
/// the number's shortest round-trip digits, rounded half away from zero when
/// a precision is asked for.
const FORMAT_SIGN_SOURCE: &str = r#"
fn __gos_fmt_sign(text: String) -> String {
    if text.starts_with("-") || text == "NaN" { text } else { "+" + text }
}
"#;

const FORMAT_EXPONENT_SOURCE: &str = r#"
fn __gos_fmt_exp(text: String, precision: i64, upper: bool) -> String {
    if text == "NaN" || text == "inf" || text == "-inf" { return text }
    let negative = text.starts_with("-")
    let body = if negative { text.substring(1, text.byte_len()) } else { text }
    let int_part, frac_part = match body.split_once(".") {
        Some(parts) => parts,
        None => (body, ""),
    }
    let digits = int_part + frac_part
    let marker = if upper { "E" } else { "e" }
    let sign = if negative { "-" } else { "" }
    let mut first = -1
    for i in 0..digits.byte_len() {
        if digits.byte_at(i) != b'0' {
            first = i
            break
        }
    }
    if first < 0 {
        let zeros = if precision > 0 { "." + "0".repeat(precision) } else { "" }
        return sign + "0" + zeros + marker + "0"
    }
    let mut exp = int_part.byte_len() - 1 - first
    let mut sig: Vec<i64> = #[]
    for i in first..digits.byte_len() { sig.push(digits.byte_at(i) - b'0' as i64) }
    while sig.len() > 1 && sig[sig.len() - 1] == 0 { let _ = sig.pop() }
    if precision >= 0 {
        let keep = precision + 1
        if sig.len() > keep {
            let round_up = sig[keep] >= 5
            sig.truncate(keep)
            if round_up {
                let mut i = keep - 1
                loop {
                    sig[i] += 1
                    if sig[i] < 10 { break }
                    sig[i] = 0
                    if i == 0 {
                        sig.insert(0, 1).unwrap_or(())
                        let _ = sig.pop()
                        exp += 1
                        break
                    }
                    i -= 1
                }
            }
        }
        while sig.len() < keep { sig.push(0) }
    }
    let mut mantissa = sig[0].to_string()
    if sig.len() > 1 {
        mantissa += "."
        for i in 1..sig.len() { mantissa += sig[i].to_string() }
    }
    sign + mantissa + marker + exp.to_string()
}
"#;

/// The format renderers `source`'s templates call, or an empty string.
#[must_use]
/// A program's tokens, lexed on first use, so every scan of one source shares
/// a single pass of the lexer.
pub(crate) struct SourceTokens<'a> {
    source: &'a str,
    tokens: std::cell::OnceCell<Vec<Token>>,
}

impl<'a> SourceTokens<'a> {
    pub(crate) fn new(source: &'a str) -> Self {
        Self {
            source,
            tokens: std::cell::OnceCell::new(),
        }
    }

    /// `source`'s tokens as a lexer pass already produced them.
    pub(crate) fn lexed(source: &'a str, tokens: Vec<Token>) -> Self {
        Self {
            source,
            tokens: std::cell::OnceCell::from(tokens),
        }
    }

    /// Every token of the source, ending with `Eof`. Whitespace and comments
    /// may or may not be among them, so a scan skips them.
    pub(crate) fn all(&self) -> &[Token] {
        self.tokens.get_or_init(|| lex(self.source))
    }

    /// `true` when some token satisfies `wanted`. Before anything has lexed
    /// the source, the lexer stops at the first match instead of reading
    /// the rest.
    pub(crate) fn any(&self, wanted: impl Fn(TokenKind) -> bool) -> bool {
        if let Some(tokens) = self.tokens.get() {
            return tokens.iter().any(|token| wanted(token.kind));
        }
        let mut map = SourceMap::new();
        let file = map.add_file("<autoderive-prescan>", String::new());
        let mut lexer = Lexer::new(self.source, file);
        loop {
            let kind = lexer.next_token().kind;
            if kind == TokenKind::Eof {
                return false;
            }
            if wanted(kind) {
                return true;
            }
        }
    }
}

fn lex(text: &str) -> Vec<Token> {
    let mut map = SourceMap::new();
    let file = map.add_file("<autoderive-scan>", String::new());
    gossamer_lex::tokenize(text, file).0
}

pub(crate) fn synthesize_format_helpers(source: &str, tokens: &SourceTokens<'_>) -> String {
    if !source.contains(":+") && !source.contains("e}") && !source.contains("E}") {
        return String::new();
    }
    let mut sign = false;
    let mut exponent = false;
    for token in tokens.all() {
        match token.kind {
            TokenKind::Eof => break,
            TokenKind::FStringLit | TokenKind::FTripleStringLit => {
                let text = source
                    .get(token.span.start as usize..token.span.end as usize)
                    .unwrap_or("");
                let triple = token.kind == TokenKind::FTripleStringLit;
                let quotes = if triple { 3 } else { 1 };
                let body = text
                    .get(1 + quotes..text.len().saturating_sub(quotes))
                    .unwrap_or("");
                let (s, e) = crate::expressions::interpolated_template_needs(body, triple);
                sign |= s;
                exponent |= e;
            }
            TokenKind::StringLit | TokenKind::TripleStringLit | TokenKind::RawStringLit { .. } => {
                let text = source
                    .get(token.span.start as usize..token.span.end as usize)
                    .unwrap_or("")
                    .trim_start_matches('r')
                    .trim_matches('#')
                    .trim_matches('"');
                let (s, e) = crate::expressions::format_template_needs(text);
                sign |= s;
                exponent |= e;
            }
            _ => {}
        }
    }
    let mut out = String::new();
    if sign {
        out.push_str(FORMAT_SIGN_SOURCE);
    }
    if exponent {
        out.push_str(FORMAT_EXPONENT_SOURCE);
    }
    out
}

/// The name the generated integer methods call `std::math::bits` by, which no
/// module of the program can have.
pub(super) const BITS_ALIAS: &str = "__gos_bits";

/// Whether `item` is named like a generated method that calls [`BITS_ALIAS`].
pub(super) fn counts_bits(item: &ImplItem) -> bool {
    matches!(item, ImplItem::Fn(decl)
        if matches!(decl.name.name.as_str(), "count_ones" | "leading_zeros" | "trailing_zeros"))
}

/// The unsigned type of `ty`'s width.
fn unsigned_of(ty: &str) -> &'static str {
    match ty {
        "i8" | "u8" => "u8",
        "i16" | "u16" => "u16",
        "i32" | "u32" => "u32",
        "isize" | "usize" => "usize",
        "i128" | "u128" => "u128",
        _ => "u64",
    }
}

/// Every method name the table declares, which a source has to mention for
/// any of it to be injected.
fn table_names() -> impl Iterator<Item = &'static str> {
    METHODS.iter().map(|m| m.name)
}

/// The methods declared for the primitive `ty` (`i64`, `char`), whether or not
/// a program calls them.
pub fn primitive_method_names(ty: &str) -> impl Iterator<Item = &'static str> {
    METHODS
        .iter()
        .filter(move |m| m.receivers.types().contains(&ty))
        .map(|m| m.name)
}

/// The names `source` spells in method (`.name(`) or associated
/// (`Type::name(`) position, and the names each primitive's own `impl`
/// blocks already define.
struct Mentions {
    called: HashSet<String>,
    defined: HashSet<(String, String)>,
}

fn scan(source: &str, lexed: &SourceTokens<'_>) -> Mentions {
    let mut tokens: Vec<(TokenKind, &str)> = Vec::new();
    code_tokens(source, lexed.all(), &mut tokens);
    let mut called = HashSet::new();
    let mut defined = HashSet::new();
    let mut i = 0;
    while i < tokens.len() {
        let (kind, _) = &tokens[i];
        let is_path_head = matches!(kind, TokenKind::Punct(Punct::Dot | Punct::ColonColon));
        if is_path_head
            && let Some((TokenKind::Ident, name)) = tokens.get(i + 1)
            && matches!(
                tokens.get(i + 2),
                Some((TokenKind::Punct(Punct::LParen), _))
            )
        {
            called.insert((*name).to_string());
        }
        // `impl char { .. fn name .. }` and `impl Trait for char { .. }`: the
        // program's own definitions. The block's bodies are code like any
        // other, so the scan goes on through them for the names they call.
        if *kind == TokenKind::Keyword(Keyword::Impl)
            && let Some((ty, open)) = impl_header_type(&tokens, i + 1)
        {
            let mut depth = 0usize;
            for (j, (kind, _)) in tokens.iter().enumerate().skip(open) {
                match kind {
                    TokenKind::Punct(Punct::LBrace) => depth += 1,
                    TokenKind::Punct(Punct::RBrace) => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    TokenKind::Keyword(Keyword::Fn) if depth == 1 => {
                        if let Some((TokenKind::Ident, name)) = tokens.get(j + 1) {
                            defined.insert((ty.to_string(), (*name).to_string()));
                        }
                    }
                    _ => {}
                }
            }
        }
        i += 1;
    }
    Mentions { called, defined }
}

/// The tokens of `source` that are code: an f-string's interpolations are
/// code too, so their tokens follow the literal's.
fn code_tokens<'a>(source: &'a str, lexed: &[Token], tokens: &mut Vec<(TokenKind, &'a str)>) {
    for token in lexed {
        if token.kind == TokenKind::Eof {
            break;
        }
        if matches!(
            token.kind,
            TokenKind::Whitespace | TokenKind::LineComment | TokenKind::BlockComment
        ) {
            continue;
        }
        let text = source
            .get(token.span.start as usize..token.span.end as usize)
            .unwrap_or("");
        if token.kind == TokenKind::FStringLit {
            // `f"text {expr} text"`: the text between the quotes, read as
            // code; the literal pieces only add names nothing calls.
            let inner = text.trim_start_matches('f').trim_matches('"');
            code_tokens(inner, &lex(inner), tokens);
        }
        tokens.push((token.kind, text));
    }
}

/// The self type of the `impl` header starting at `at` when it is a bare
/// name, with the index of the `{` opening the block. The name after `for`
/// is the self type of a trait impl.
fn impl_header_type<'a>(tokens: &[(TokenKind, &'a str)], at: usize) -> Option<(&'a str, usize)> {
    let open = at
        + tokens[at..]
            .iter()
            .position(|(kind, _)| matches!(kind, TokenKind::Punct(Punct::LBrace | Punct::Semi)))?;
    if !matches!(tokens[open].0, TokenKind::Punct(Punct::LBrace)) {
        return None;
    }
    let header = &tokens[at..open];
    let self_ty = match header
        .iter()
        .position(|(kind, _)| *kind == TokenKind::Keyword(Keyword::For))
    {
        Some(for_at) => &header[for_at + 1..],
        None => header,
    };
    match self_ty {
        [(TokenKind::Ident, name)] => Some((name, open)),
        _ => None,
    }
}

/// Gossamer source declaring the primitive methods `source` names, or an
/// empty string when it names none.
#[must_use]
pub(crate) fn synthesize_primitive_surface(source: &str, tokens: &SourceTokens<'_>) -> String {
    if !table_names().any(|name| source.contains(name)) {
        return String::new();
    }
    let mentions = scan(source, tokens);
    // The requested methods, closed over the methods their bodies call.
    let mut wanted: BTreeSet<&'static str> = table_names()
        .filter(|name| mentions.called.contains(*name))
        .collect();
    loop {
        let before = wanted.len();
        let extra: Vec<&'static str> = METHODS
            .iter()
            .filter(|m| wanted.contains(m.name))
            .flat_map(|m| m.needs.iter().copied())
            .collect();
        wanted.extend(extra);
        if wanted.len() == before {
            break;
        }
    }
    if wanted.is_empty() {
        return String::new();
    }
    let mut by_type: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for m in METHODS.iter().filter(|m| wanted.contains(m.name)) {
        for ty in m.receivers.types() {
            if mentions
                .defined
                .contains(&((*ty).to_string(), m.name.to_string()))
            {
                continue;
            }
            // A generic receiver keeps its `T` as the impl's own parameter.
            if *ty == "Vec" {
                by_type.entry(ty).or_default().push(m.source.to_string());
                continue;
            }
            let body = m
                .source
                .replace("(T,", &format!("({ty},"))
                .replace("T::", &format!("{ty}::"))
                .replace(": T", &format!(": {ty}"))
                .replace("-> T", &format!("-> {ty}"))
                .replace("<T>", &format!("<{ty}>"))
                .replace("as% U", &format!("as% {}", unsigned_of(ty)))
                .replace("as U", &format!("as {}", unsigned_of(ty)))
                .replace("as T", &format!("as {ty}"))
                .replace("-> U", &format!("-> {}", unsigned_of(ty)));
            by_type.entry(ty).or_default().push(body);
        }
    }
    let mut out = String::from("\n");
    if by_type.contains_key("char") {
        out.push_str(CHAR_HELPERS);
    }
    for (ty, methods) in by_type {
        if ty == "Vec" {
            out.push_str("impl<T> Vec<T> {\n");
        } else {
            out.push_str(&format!("impl {ty} {{\n"));
        }
        for body in methods {
            out.push_str("    ");
            out.push_str(&body);
            out.push('\n');
        }
        out.push_str("}\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::SourceTokens;

    fn synthesize_primitive_surface(source: &str) -> String {
        super::synthesize_primitive_surface(source, &SourceTokens::new(source))
    }

    #[test]
    fn a_trait_impl_on_a_primitive_keeps_its_own_method() {
        let source = "trait P { fn pow(&self, e: i64) -> i64 }\n\
                      impl P for i64 { fn pow(&self, e: i64) -> i64 { e } }\n\
                      fn main() { let x = 2.pow(3) }";
        assert!(!synthesize_primitive_surface(source).contains("impl i64"));
    }

    #[test]
    fn a_method_named_only_inside_an_impl_is_declared() {
        let src = "struct K {}\n\
                   impl K { fn make(c: u32) -> Option<char> { char::from_u32(c) } }\n\
                   fn main() {}";
        assert!(synthesize_primitive_surface(src).contains("fn from_u32("));
    }

    #[test]
    fn a_program_naming_no_method_gets_no_surface() {
        assert!(synthesize_primitive_surface("fn main() { let x = 1 }").is_empty());
    }

    #[test]
    fn a_named_method_is_declared_with_the_methods_it_calls() {
        let out = synthesize_primitive_surface("fn main() { let _ = 5.count_zeros() }");
        assert!(out.contains("impl i64 {"));
        assert!(out.contains("fn count_zeros(&self) -> i64"));
        assert!(out.contains("fn count_ones(&self) -> i64"));
        assert!(out.contains("impl u8 {"));
        assert!(!out.contains("fn checked_mul"));
    }

    #[test]
    fn a_method_the_program_defines_is_left_to_it() {
        let src = "impl char { fn is_alphabetic(&self) -> bool { true } }\n\
                   fn main() { let _ = 'a'.is_alphabetic() }";
        let out = synthesize_primitive_surface(src);
        assert!(!out.contains("fn is_alphabetic"), "{out}");
    }

    #[test]
    fn char_methods_reach_unicode_through_the_helper_module() {
        let out = synthesize_primitive_surface("fn main() { let _ = 'a'.is_alphabetic() }");
        assert!(out.contains("mod __gos_prim_char"));
        assert!(out.contains("impl char {"));
    }
}
