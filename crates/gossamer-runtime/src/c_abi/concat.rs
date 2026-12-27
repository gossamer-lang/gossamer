#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::similar_names)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::same_length_and_capacity)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::cast_ptr_alignment)]
#![allow(clippy::ptr_as_ptr)]
#![allow(static_mut_refs)]
#![allow(clippy::wildcard_imports)]

use std::os::raw::c_char;

use super::*;

// ---------------------------------------------------------------
// Concat buffer - backing store for `__concat` / `format!`.
// Thread-local so `go { format!(...) }` calls don't trample
// each other.
// ---------------------------------------------------------------

thread_local! {
    static CONCAT_BUF: std::cell::RefCell<ConcatText> = const {
        std::cell::RefCell::new(ConcatText::new())
    };
}

/// The longest text held in words.
const WORD_TEXT_BYTES: usize = 32;

/// The largest magnitude [`decimal_word`] takes: fifteen digits, which leave
/// room for a sign in sixteen bytes.
const WORD_DECIMAL_MAX: u64 = 999_999_999_999_999;

/// The text a concat has joined so far.
///
/// Text of up to [`WORD_TEXT_BYTES`] is held as two little-endian words that
/// each piece is shifted into. A processor hands a recent write only to a load
/// it covers, so joining short pieces in a byte buffer would make the copy out
/// of it wait for every one of those writes to reach the cache.
struct ConcatText {
    lo: u128,
    hi: u128,
    len: usize,
    /// All of the text once it is too long for the words; `len` stays at the
    /// length it had then.
    long: Vec<u8>,
    is_long: bool,
}

impl ConcatText {
    const fn new() -> Self {
        Self {
            lo: 0,
            hi: 0,
            len: 0,
            long: Vec::new(),
            is_long: false,
        }
    }

    fn clear(&mut self) {
        (self.lo, self.hi, self.len, self.is_long) = (0, 0, 0, false);
        self.long.clear();
        // One long text does not keep its room for the life of the thread.
        if self.long.capacity() > 4096 {
            self.long = Vec::new();
        }
    }

    /// Appends the `n` low bytes of `piece`, whose other bytes are zero.
    #[inline]
    fn push_word(&mut self, piece: u128, n: usize) {
        debug_assert!(n <= 16);
        let at = self.len;
        if self.is_long || at + n > WORD_TEXT_BYTES {
            self.push_long(&piece.to_le_bytes()[..n]);
            return;
        }
        if at >= 16 {
            // A full pair of words takes only an empty piece.
            self.hi |= piece.checked_shl(8 * (at as u32 - 16)).unwrap_or(0);
        } else {
            self.lo |= piece << (8 * at);
            self.hi |= piece.checked_shr(128 - 8 * at as u32).unwrap_or(0);
        }
        self.len = at + n;
    }

    #[inline]
    fn push(&mut self, bytes: &[u8]) {
        if self.is_long || self.len + bytes.len() > WORD_TEXT_BYTES {
            self.push_long(bytes);
        } else if bytes.len() <= 16 {
            self.push_word(short_word(bytes), bytes.len());
        } else {
            let (first, rest) = bytes.split_at(16);
            self.push_word(short_word(first), 16);
            self.push_word(short_word(rest), rest.len());
        }
    }

    #[cold]
    #[inline(never)]
    fn start_long(&mut self) {
        self.is_long = true;
        self.long.reserve(256);
        let mut held = [0u8; WORD_TEXT_BYTES];
        held[..16].copy_from_slice(&self.lo.to_le_bytes());
        held[16..].copy_from_slice(&self.hi.to_le_bytes());
        self.long.extend_from_slice(&held[..self.len]);
    }

    fn push_long(&mut self, bytes: &[u8]) {
        if !self.is_long {
            self.start_long();
        }
        self.long.extend_from_slice(bytes);
    }

    fn finish(&self) -> *mut c_char {
        if self.is_long {
            alloc_cstring(&self.long)
        } else {
            crate::c_abi::string::alloc_word_text(self.lo, self.hi, self.len)
        }
    }
}

/// The bytes of `bytes`, at most sixteen, as the low bytes of a word.
#[inline]
fn short_word(bytes: &[u8]) -> u128 {
    let n = bytes.len();
    if let (Some(first), Some(last)) = (bytes.first_chunk::<8>(), bytes.last_chunk::<8>()) {
        let first = u128::from(u64::from_le_bytes(*first));
        let last = u128::from(u64::from_le_bytes(*last));
        first | ((last >> (8 * (16 - n))) << 64)
    } else if let (Some(first), Some(last)) = (bytes.first_chunk::<4>(), bytes.last_chunk::<4>()) {
        let first = u64::from(u32::from_le_bytes(*first));
        let last = u64::from(u32::from_le_bytes(*last));
        u128::from(first | ((last >> (8 * (8 - n))) << 32))
    } else {
        bytes
            .iter()
            .rev()
            .fold(0, |word, byte| (word << 8) | u128::from(*byte))
    }
}

/// The two decimal digits of each number below a hundred, the tens digit in
/// the low byte.
const DIGIT_PAIRS: [u16; 100] = {
    let mut pairs = [0u16; 100];
    let mut n = 0;
    while n < 100 {
        pairs[n] = u16::from_le_bytes([b'0' + (n / 10) as u8, b'0' + (n % 10) as u8]);
        n += 1;
    }
    pairs
};

/// The decimal digits of `n`, at most [`WORD_DECIMAL_MAX`], as the low bytes
/// of a word, with how many there are.
#[inline]
fn decimal_word(mut n: u64) -> (u128, usize) {
    let mut word = 0u128;
    let mut len = 0;
    while n >= 100 {
        word = (word << 16) | u128::from(DIGIT_PAIRS[(n % 100) as usize]);
        n /= 100;
        len += 2;
    }
    if n >= 10 {
        ((word << 16) | u128::from(DIGIT_PAIRS[n as usize]), len + 2)
    } else {
        ((word << 8) | u128::from(b'0' + n as u8), len + 1)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_init() {
    ffi_entry!({ CONCAT_BUF.with(|b| b.borrow_mut().clear()) });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_concat_str(s: *const c_char) {
    ffi_entry!({
        if s.is_null() {
            return;
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let bytes = unsafe { crate::c_abi::gos_str_arg_bytes(s) };
        CONCAT_BUF.with(|b| b.borrow_mut().push(bytes));
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_i64(n: i64) {
    ffi_entry!({
        let magnitude = n.unsigned_abs();
        if magnitude <= WORD_DECIMAL_MAX {
            let (mut word, mut len) = decimal_word(magnitude);
            if n < 0 {
                word = (word << 8) | u128::from(b'-');
                len += 1;
            }
            CONCAT_BUF.with(|b| b.borrow_mut().push_word(word, len));
            return;
        }
        // `itoa` formats into a stack buffer, without the `fmt` machinery.
        let mut digits = itoa::Buffer::new();
        let text = digits.format(n);
        CONCAT_BUF.with(|b| b.borrow_mut().push(text.as_bytes()));
    });
}

/// Appends an *unsigned* 64-bit integer to the concat buffer.
/// Used when the source TyKind is `u8/u16/u32/u64/u128/usize` so
/// values `>= 2^63` print as their true magnitude rather than the
/// sign-flipped two's-complement view a single `i64` printer would
/// produce.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_u64(n: u64) {
    ffi_entry!({
        if n <= WORD_DECIMAL_MAX {
            let (word, len) = decimal_word(n);
            CONCAT_BUF.with(|b| b.borrow_mut().push_word(word, len));
            return;
        }
        let mut digits = itoa::Buffer::new();
        let text = digits.format(n);
        CONCAT_BUF.with(|b| b.borrow_mut().push(text.as_bytes()));
    });
}

/// A 128-bit zero, which compiled code reads in place of a `None` carrier's
/// boxed 128-bit payload.
#[unsafe(no_mangle)]
#[allow(
    non_upper_case_globals,
    reason = "the symbol is the runtime's `gos_rt_` name, which compiled code links against"
)]
pub static gos_rt_wide_zero: [i64; 2] = [0, 0];

/// The 128-bit integer whose low and high words compiled code passes in two
/// registers, which every target's C ABI agrees on.
#[must_use]
pub fn wide_from_words(lo: u64, hi: u64) -> u128 {
    (u128::from(hi) << 64) | u128::from(lo)
}

/// Appends an `i128`, passed as its low and high words.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_i128(lo: u64, hi: u64) {
    ffi_entry!({
        let mut digits = itoa::Buffer::new();
        let text = digits.format(wide_from_words(lo, hi) as i128);
        CONCAT_BUF.with(|b| b.borrow_mut().push(text.as_bytes()));
    });
}

/// Appends a `u128`, passed as its low and high words.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_u128(lo: u64, hi: u64) {
    ffi_entry!({
        let mut digits = itoa::Buffer::new();
        let text = digits.format(wide_from_words(lo, hi));
        CONCAT_BUF.with(|b| b.borrow_mut().push(text.as_bytes()));
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_f64(x: f64) {
    ffi_entry!({
        let mut text = crate::builtins::FloatText::new();
        let digits = crate::builtins::f64_display(x, &mut text);
        CONCAT_BUF.with(|b| b.borrow_mut().push(digits));
    });
}

/// Appends `x` to the concat buffer in its `{:?}` spelling: an integral
/// value keeps a `.0` and an out-of-window magnitude switches to exponent
/// form, so the text always reads back as a float.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_f64_debug(x: f64) {
    ffi_entry!({
        let s = crate::builtins::format_float_debug(x);
        CONCAT_BUF.with(|b| b.borrow_mut().push(s.as_bytes()));
    });
}

/// Appends `x` to the concat buffer with `prec` fractional digits.
/// Used by the `{:.N}` lowering when the surrounding `__concat`
/// pipeline can route the value directly without an intermediate
/// allocation.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_f64_prec(x: f64, prec: i64) {
    ffi_entry!({
        let prec = prec.clamp(0, 64) as usize;
        let s = format!("{x:.prec$}");
        CONCAT_BUF.with(|b| b.borrow_mut().push(s.as_bytes()));
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_bool(b: i32) {
    ffi_entry!({
        let s = if b != 0 { "true" } else { "false" };
        CONCAT_BUF.with(|buf| buf.borrow_mut().push(s.as_bytes()));
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_char(c: i32) {
    ffi_entry!({
        let ch = char::from_u32(c as u32).unwrap_or('\u{FFFD}');
        let s = ch.to_string();
        CONCAT_BUF.with(|b| b.borrow_mut().push(s.as_bytes()));
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_concat_finish() -> *mut c_char {
    ffi_entry!({ CONCAT_BUF.with(|b| { b.borrow().finish() }) })
}

/// Returns the cause of `err` wrapped in an `Option<errors::Error>`
/// `GosResult` handle (`disc=0/Some` holding a share of its own for
/// non-null, `disc=1/None` for null). Lets the match on `error.cause()`
/// see a real discriminant and terminate the cause-chain walk.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_error_cause(err: *const GosError) -> i128 {
    ffi_entry!({
        let cause = if err.is_null() {
            std::ptr::null_mut::<GosError>()
        } else {
            // SAFETY: `err` is non-null on this branch and live for the call (C-ABI contract).
            unsafe { (*err).cause.as_ptr() }
        };
        // The `Some` arm carries a share of its own, released with the
        // `Option`, so the cause outlives the error it was read from.
        let (disc, payload) = if cause.is_null() {
            (1, 0)
        } else {
            // SAFETY: `cause` is non-null here and a live error `err` holds a share of.
            unsafe { crate::c_abi::errors::retain_error(cause) };
            (0, cause as i64)
        };
        crate::c_abi::result::pack_result(disc, payload)
    })
}

/// Substring search over raw bytes, so a message or needle containing an
/// interior NUL still matches on its full content.
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty()
        || (haystack.len() >= needle.len() && haystack.windows(needle.len()).any(|w| w == needle))
}

/// Walks the cause chain looking for a substring match.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_error_is(err: *const GosError, needle: *const c_char) -> i64 {
    ffi_entry!({
        if err.is_null() || needle.is_null() {
            return 0;
        }
        // SAFETY: `needle` is a String argument from compiled code, null or a live string body for the whole call.
        let needle = unsafe { crate::c_abi::gos_str_arg_bytes(needle) };
        let mut cur = err;
        while !cur.is_null() {
            // SAFETY: `cur` is non-null (the loop condition) and a live error: `err` per the
            // C-ABI contract, then each cause.
            let m = unsafe { (*cur).message };
            if !m.is_null()
                && contains_bytes(
                    // SAFETY: a non-null message is the runtime string the error owns.
                    unsafe { crate::c_abi::gos_str_arg_bytes(m.as_ptr()) },
                    needle,
                )
            {
                return 1;
            }
            // SAFETY: `cur` is non-null (the loop condition), and a live error's `cause` is null
            // or a share of a live error, so the chain walk only reaches live errors.
            cur = unsafe { (*cur).cause.as_ptr() };
        }
        0
    })
}

/// The top message of the error `err` names, or `None` for a null error or one
/// with no message.
///
/// # Safety
/// `err` is null or a live error.
unsafe fn error_message_of(err: *const GosError) -> Option<String> {
    // SAFETY: this `unsafe fn`'s caller passes `err` null or live.
    let err = unsafe { err.as_ref() }?;
    let message = err.message.as_ptr();
    // SAFETY: a non-null message is the runtime string the live error owns.
    (!message.is_null()).then(|| unsafe { crate::c_abi::gos_str_arg_string(message) })
}

/// `Some` of one error whose message joins `parts` with "; ", or `None` when
/// there is nothing to join.
fn joined_error(parts: &[String]) -> i128 {
    if parts.is_empty() {
        return crate::c_abi::result::pack_result(1, 0);
    }
    let combined = parts.join("; ");
    // SAFETY: the message is a fresh string and there is no cause.
    let err = unsafe {
        super::errors::error_alloc(
            alloc_cstring(combined.as_bytes()),
            std::ptr::null_mut(),
            Vec::new(),
        )
    };
    crate::c_abi::result::pack_result(0, err as i64)
}

/// Joins every error message in the `len` errors at `ptr` with "; " and
/// returns `Some(joined_error)` as a `*mut GosResult`; `None` when the array
/// is null or holds no message. `ptr` is the compiled tier's fixed-size array
/// of `GosError*` elements and `len` its compile-time count.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_errors_join(ptr: *const *mut GosError, len: i64) -> i128 {
    ffi_entry!({
        let count = usize::try_from(len).unwrap_or(0);
        if ptr.is_null() || count == 0 {
            return joined_error(&[]);
        }
        // SAFETY: `ptr` is non-null (checked above) and addresses `count` error words (C-ABI
        // contract).
        let errors = unsafe { std::slice::from_raw_parts(ptr, count) };
        let parts: Vec<String> = errors
            .iter()
            // SAFETY: each element is null or a live error (C-ABI contract), which
            // `error_message_of` accepts.
            .filter_map(|&err| unsafe { error_message_of(err) })
            .collect();
        joined_error(&parts)
    })
}

/// Joins every error in `vec` (a `Vec<errors::Error>`) with "; " and returns
/// `Some(joined_error)` as a `*mut GosResult`; `None` when `vec` is null or
/// holds no message.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_errors_join_vec(vec: *mut GosVec) -> i128 {
    ffi_entry!({
        // SAFETY: `vec` is this shim's argument, null or a live `Vec<errors::Error>` (C-ABI
        // contract).
        let Some(errors) = (unsafe { crate::c_abi::vec::VecView::of(vec) }) else {
            return joined_error(&[]);
        };
        let parts: Vec<String> = (0..errors.len())
            // SAFETY: each element of a `Vec<errors::Error>` is null or a live error (C-ABI
            // contract), which `error_message_of` accepts.
            .filter_map(|i| unsafe { error_message_of(errors.pointer_at::<GosError>(i)) })
            .collect();
        joined_error(&parts)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text `finish` answers, whose string is given back.
    fn finished(text: &ConcatText) -> Vec<u8> {
        let s = text.finish();
        // SAFETY: `s` is the string `finish` just made, held here alone.
        unsafe {
            let bytes = crate::c_abi::gos_str_arg_bytes(s).to_vec();
            crate::c_abi::string::gos_rt_str_free_typed(s);
            bytes
        }
    }

    #[test]
    fn joined_pieces_equal_their_bytes_at_every_length_and_split() {
        let source: Vec<u8> = (0..80).map(|i| b'!' + i).collect();
        let mut text = ConcatText::new();
        for first in 0..=40 {
            for second in 0..=40 {
                text.clear();
                text.push(&source[..first]);
                text.push(&source[first..first + second]);
                assert_eq!(finished(&text), &source[..first + second]);
            }
        }
    }

    #[test]
    fn text_past_the_words_keeps_what_was_joined_before_it() {
        let mut text = ConcatText::new();
        for _ in 0..9 {
            text.push(b"abcde");
        }
        text.push_word(short_word(b"xyz"), 3);
        let mut expected = b"abcde".repeat(9);
        expected.extend_from_slice(b"xyz");
        assert_eq!(finished(&text), expected);
        text.clear();
        text.push(b"new");
        assert_eq!(finished(&text), b"new");
    }

    #[test]
    fn non_ascii_text_is_joined_whole() {
        let mut text = ConcatText::new();
        text.push("caf\u{e9} ".as_bytes());
        text.push("\u{1f980}!".as_bytes());
        assert_eq!(finished(&text), "caf\u{e9} \u{1f980}!".as_bytes());
    }

    #[test]
    fn decimal_words_spell_the_number() {
        let powers = (0..15).map(|p| 10u64.pow(p));
        for n in powers.flat_map(|p| [p - 1, p, p + 1, p * 7 + 5]) {
            let n = n.min(WORD_DECIMAL_MAX);
            let (word, len) = decimal_word(n);
            assert_eq!(&word.to_le_bytes()[..len], n.to_string().as_bytes());
        }
    }
}
