//! Typed serde for compiled code: the reader `from_json::<T>` decodes through
//! and the writer `to_json::<T>` encodes into.
//!
//! The decode and encode walks themselves are code the compiler generates per
//! type (`gossamer-hir`'s serde pass). These entries are the steps it calls:
//! [`gossamer_core::json::typed::TypedReader`] behind a reader handle, and a
//! byte buffer behind a writer handle. The VM's builtins of the same names
//! drive the same reader, so every tier decodes alike.

use std::os::raw::c_char;

use gossamer_core::json::typed;

use super::errors::GosError;
use super::json::GosJson;
use super::{alloc_cstring, gos_str_arg_bytes};

/// The text of a String argument, empty for null or for bytes that are not
/// UTF-8.
///
/// # Safety
///
/// `s` is null or a live string body for the whole call.
unsafe fn text_arg<'a>(s: *const c_char) -> &'a str {
    if s.is_null() {
        return "";
    }
    // SAFETY: the caller passes a live string body.
    unsafe { super::string::gos_str_arg_text(s) }
}

/// The text a reader walks: a share of the caller's `String`, held for the
/// walk instead of a copy, or text the reader made itself.
enum ReaderText {
    /// A `String` argument the reader took a share of, released on drop, and
    /// its content, checked as UTF-8 once when the reader opened.
    Shared {
        body: *const c_char,
        text: *const u8,
        len: usize,
    },
    Owned(String),
}

impl AsRef<str> for ReaderText {
    fn as_ref(&self) -> &str {
        match self {
            // SAFETY: the reader holds a share of the string, so the content
            // `text..text + len` stays live and unchanged until the drop
            // below, and `rd_new` checked it is UTF-8 before sharing it.
            Self::Shared { text, len, .. } => unsafe {
                std::str::from_utf8_unchecked(std::slice::from_raw_parts(*text, *len))
            },
            Self::Owned(text) => text,
        }
    }
}

impl Drop for ReaderText {
    fn drop(&mut self) {
        if let Self::Shared { body, .. } = *self {
            // SAFETY: gives back the share `rd_new` took.
            unsafe { super::string::gos_rt_str_free_typed(body.cast_mut()) };
        }
    }
}

type TypedReader = typed::TypedReader<ReaderText>;

/// Runs `f` on the reader handle `r` names, or answers `fallback` for none.
///
/// # Safety
///
/// `r` is zero or a handle `gos_rt_serde_rd_new` answered that nothing else
/// uses for the call.
unsafe fn with_reader<T>(r: i64, fallback: T, f: impl FnOnce(&mut TypedReader) -> T) -> T {
    // SAFETY: the caller provides the same reader-handle contract.
    unsafe { with_reader_or_else(r, || fallback, f) }
}

/// Like `with_reader`, but only constructs an owned fallback for a missing reader.
///
/// # Safety
///
/// The reader-handle contract is the same as `with_reader`.
unsafe fn with_reader_or_else<T>(
    r: i64,
    fallback: impl FnOnce() -> T,
    f: impl FnOnce(&mut TypedReader) -> T,
) -> T {
    if r == 0 {
        return fallback();
    }
    // SAFETY: a nonzero handle is the address `gos_rt_serde_rd_new` leaked,
    // live until `gos_rt_serde_rd_free`, and the caller holds it alone.
    let reader = unsafe { &mut *(r as *mut TypedReader) };
    f(reader)
}

/// Runs `f` on the bytes the writer handle `w` names.
///
/// # Safety
///
/// `w` is zero or a handle `gos_rt_serde_wr_new` answered that nothing else
/// uses for the call.
unsafe fn with_writer(w: i64, f: impl FnOnce(&mut Vec<u8>)) {
    // SAFETY: the caller's contract.
    unsafe { with_writer_state(w, |writer| f(&mut writer.bytes)) };
}

/// Runs `f` on the writer the handle `w` names.
///
/// # Safety
///
/// As for [`with_writer`].
unsafe fn with_writer_state(w: i64, f: impl FnOnce(&mut SerdeWriter)) {
    if w == 0 {
        return;
    }
    // SAFETY: a nonzero handle is the address `gos_rt_serde_wr_new` leaked,
    // live until a finish releases it, and the caller holds it alone.
    let writer = unsafe { &mut *(w as *mut SerdeWriter) };
    f(writer);
}

/// The bytes a writer step's literal argument names: `len` bytes at `text`.
///
/// # Safety
///
/// `text` is null or the compiler's literal, whose body holds `len` bytes.
#[inline]
unsafe fn literal<'a>(text: *const c_char, len: i64) -> &'a [u8] {
    match usize::try_from(len) {
        Ok(len) if !text.is_null() && len > 0 => {
            // SAFETY: `text` is the compiler's literal holding at least `len`
            // bytes (this function's contract).
            unsafe { std::slice::from_raw_parts(text.cast::<u8>(), len) }
        }
        _ => &[],
    }
}

/// The bytes of a `String` argument, empty for null.
///
/// # Safety
///
/// `text` is null or a live `String` body.
#[inline]
unsafe fn string_bytes<'a>(text: *const c_char) -> &'a [u8] {
    if text.is_null() {
        b""
    } else {
        // SAFETY: `text` is a live `String` body (this function's contract).
        unsafe { gos_str_arg_bytes(text) }
    }
}

/// How each writer step spells its value, shared by the step alone and by
/// the step that writes a literal first.
mod put {
    use super::super::json_escape::{append, append_i64, append_quoted, append_u64};
    use super::SerdeWriter;

    #[inline]
    pub(super) fn i64(writer: &mut SerdeWriter, key: &[u8], value: i64) {
        append_i64(&mut writer.bytes, key, value);
    }

    #[inline]
    pub(super) fn u64(writer: &mut SerdeWriter, key: &[u8], value: u64) {
        append_u64(&mut writer.bytes, key, value);
    }

    #[inline]
    pub(super) fn f64(writer: &mut SerdeWriter, value: f64) {
        if value.is_finite() {
            let mut text = crate::builtins::FloatText::new();
            append(
                &mut writer.bytes,
                crate::builtins::f64_display(value, &mut text),
            );
        } else {
            append(&mut writer.bytes, b"null");
        }
    }

    #[inline]
    pub(super) fn f32(writer: &mut SerdeWriter, value: f64) {
        if value.is_finite() {
            append(
                &mut writer.bytes,
                crate::builtins::format_f32(value).as_bytes(),
            );
        } else {
            append(&mut writer.bytes, b"null");
        }
    }

    #[inline]
    pub(super) fn f64_tree(writer: &mut SerdeWriter, value: f64) {
        writer.note_float(value);
        crate::builtins::write_json_tree_float(&mut writer.bytes, value);
    }

    #[inline]
    pub(super) fn f32_tree(writer: &mut SerdeWriter, value: f64) {
        f64_tree(writer, crate::builtins::f32_as_decimal_double(value));
    }

    #[inline]
    pub(super) fn bool(writer: &mut SerdeWriter, value: i32) {
        append(
            &mut writer.bytes,
            if value != 0 { b"true" } else { b"false" },
        );
    }

    #[inline]
    pub(super) fn char(writer: &mut SerdeWriter, value: i32) {
        let c = u32::try_from(value)
            .ok()
            .and_then(char::from_u32)
            .unwrap_or('\u{FFFD}');
        let mut buf = [0u8; 4];
        let text = c.encode_utf8(&mut buf);
        append_quoted(&mut writer.bytes, b"", text.as_bytes());
    }

    #[inline]
    pub(super) fn str(writer: &mut SerdeWriter, key: &[u8], bytes: &[u8]) {
        append_quoted(&mut writer.bytes, key, bytes);
    }
}

/// A typed writer: the text written so far, the first float written that
/// JSON has no number for, and the keys of the maps the walk is inside.
#[derive(Debug, Default)]
pub struct SerdeWriter {
    /// The text, after the string header a finished writer's text keeps.
    pub bytes: Vec<u8>,
    /// The first NaN or infinity a `json::encode` walk wrote as `null`.
    pub non_finite: Option<f64>,
    maps: MapWalks,
}

/// The keys of every map a walk has begun and not ended, innermost last, kept
/// across walks so a map written after the first reuses their storage.
#[derive(Debug, Default)]
struct MapWalks {
    /// Every key's bytes, one after another.
    keys: Vec<u8>,
    /// Each key's range in `keys`, in byte order within its map.
    spans: Vec<(usize, usize)>,
    /// Per open map, its first span and whether a member has been written.
    levels: Vec<(usize, bool)>,
}

impl SerdeWriter {
    /// A writer appending to `bytes`.
    #[must_use]
    pub fn with_bytes(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            non_finite: None,
            maps: MapWalks::default(),
        }
    }

    /// Notes `value` when JSON has no number for it.
    pub fn note_float(&mut self, value: f64) {
        if !value.is_finite() && self.non_finite.is_none() {
            self.non_finite = Some(value);
        }
    }

    /// Begins a walk of a map with these keys, answering how many it has. The
    /// keys are copied and put in byte order, the order `keys()` answers on
    /// every tier, so the map is free to change while the walk reads it.
    pub fn begin_map<'a>(&mut self, keys: impl IntoIterator<Item = &'a [u8]>) -> usize {
        let walks = &mut self.maps;
        let first = walks.spans.len();
        for key in keys {
            let start = walks.keys.len();
            walks.keys.extend_from_slice(key);
            walks.spans.push((start, walks.keys.len()));
        }
        let text = &walks.keys;
        walks.spans[first..].sort_unstable_by(|a, b| text[a.0..a.1].cmp(&text[b.0..b.1]));
        walks.levels.push((first, false));
        walks.spans.len() - first
    }

    /// The key at `index` of the innermost map walk.
    #[must_use]
    pub fn map_key(&self, index: usize) -> &[u8] {
        let walks = &self.maps;
        let Some(&(first, _)) = walks.levels.last() else {
            return &[];
        };
        match walks.spans.get(first + index) {
            Some(&(start, end)) => &walks.keys[start..end],
            None => &[],
        }
    }

    /// Writes the member key at `index` of the innermost map walk, quoted and
    /// escaped as `json::encode` writes a string, after the `,` that follows
    /// a member already written, and before its `:`.
    pub fn write_map_key(&mut self, index: usize) {
        let walks = &mut self.maps;
        let Some((first, written)) = walks.levels.last_mut() else {
            return;
        };
        let Some(&(start, end)) = walks.spans.get(*first + index) else {
            return;
        };
        if std::mem::replace(written, true) {
            self.bytes.push(b',');
        }
        self.bytes.push(b'"');
        super::json_escape::json_escape_into(&walks.keys[start..end], &mut self.bytes);
        self.bytes.extend_from_slice(b"\":");
    }

    /// Ends the innermost map walk.
    pub fn end_map(&mut self) {
        let walks = &mut self.maps;
        let Some((first, _)) = walks.levels.pop() else {
            return;
        };
        let start = walks
            .spans
            .get(first)
            .map_or(walks.keys.len(), |span| span.0);
        walks.keys.truncate(start);
        walks.spans.truncate(first);
    }
}

/// Why `json::encode` refuses a value holding `value`, a NaN or an infinity.
#[must_use]
pub fn non_finite_message(value: f64) -> String {
    let spelled = if value.is_nan() {
        "NaN"
    } else if value > 0.0 {
        "inf"
    } else {
        "-inf"
    };
    format!("json::encode: {spelled} has no JSON number (RFC 8259 section 6)")
}

fn index_arg(index: i64) -> usize {
    usize::try_from(index).unwrap_or(usize::MAX)
}

/// Opens a reader over `text`, which it reads as `json::parse` would.
///
/// The reader takes a share of the string rather than copying it: the
/// caller may release its own share once this call is its last use, and the
/// text stays live until `rd_free` gives the reader's share back.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_new(text: *const c_char) -> i64 {
    ffi_entry!({
        let owned = |text: &str| TypedReader::over(ReaderText::Owned(text.to_owned()));
        let reader = if text.is_null() {
            owned("")
        } else {
            // SAFETY: `text` is this shim's String argument, live for the call.
            let bytes = unsafe { gos_str_arg_bytes(text) };
            // SAFETY: as above.
            let known_utf8 = unsafe { super::string::typed_str_known_utf8(text) };
            if known_utf8 || std::str::from_utf8(bytes).is_ok() {
                // SAFETY: as above; the share lives in the reader until
                // `ReaderText`'s drop gives it back.
                unsafe { super::string::gos_rt_str_retain_typed(text) };
                TypedReader::over(ReaderText::Shared {
                    body: text,
                    text: bytes.as_ptr(),
                    len: bytes.len(),
                })
            } else {
                match gossamer_core::json::validate(bytes) {
                    Ok(_) => owned(""),
                    Err(error) => TypedReader::rejected(ReaderText::Owned(String::new()), &error),
                }
            }
        };
        Box::into_raw(Box::new(reader)) as i64
    })
}

/// Opens a reader over the `json::Value` `j`, for `json::from_value::<T>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_new_value(j: *const GosJson) -> i64 {
    ffi_entry!({
        // SAFETY: `j` is this shim's json::Value argument, live for the call.
        let text = unsafe { super::json::json_value_text(j) };
        Box::into_raw(Box::new(TypedReader::over(ReaderText::Owned(text)))) as i64
    })
}

/// A reader over `text` converted to JSON by `convert`, or one that has
/// failed with the conversion's message.
fn converted_reader(converted: Result<String, String>) -> i64 {
    let reader = match converted {
        Ok(json) => TypedReader::over(ReaderText::Owned(json)),
        Err(message) => TypedReader::failing(ReaderText::Owned(String::new()), &message),
    };
    Box::into_raw(Box::new(reader)) as i64
}

/// Opens a reader over a YAML document, for `yaml::decode::<T>`, reading a
/// key a mapping repeats as the `duplicates` policy index says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_new_yaml(text: *const c_char, duplicates: i64) -> i64 {
    ffi_entry!({
        // SAFETY: `text` is this shim's String argument, live for the call or null.
        let text = unsafe { text_arg(text) };
        converted_reader(
            crate::yaml_node::decode_json_with(
                text,
                crate::yaml_node::max_depth(),
                crate::yaml_node::max_size(),
                gossamer_core::json::DuplicateKeys::from_index(duplicates),
            )
            .and_then(|value| serde_json::to_string(&value).map_err(|e| e.to_string())),
        )
    })
}

/// Opens a reader over a TOML document, for `toml::decode::<T>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_new_toml(text: *const c_char) -> i64 {
    ffi_entry!({
        // SAFETY: `text` is this shim's String argument, live for the call or null.
        let text = unsafe { text_arg(text) };
        converted_reader(crate::codec::json_convert::toml_to_json(text))
    })
}

/// Releases a reader.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_free(r: i64) {
    ffi_entry!({
        if r != 0 {
            // SAFETY: the handle is the address `gos_rt_serde_rd_new` leaked,
            // released once.
            drop(unsafe { Box::from_raw(r as *mut TypedReader) });
        }
    });
}

/// Sets what a key an object of the reader's document repeats reads as, by
/// its `json::DuplicateKeys` policy index.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_duplicates(r: i64, duplicates: i64) {
    ffi_entry!({
        let policy = gossamer_core::json::DuplicateKeys::from_index(duplicates);
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, (), |reader| reader.set_duplicate_keys(policy)) };
    });
}

/// Ends the read, checking the document against the parser where it needs
/// to, and answers whether the read failed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_failed(r: i64) -> i8 {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        i8::from(unsafe { with_reader(r, false, TypedReader::finish) })
    })
}

/// The failure as an `errors::Error`: its path, then its message.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_error(r: i64) -> *mut GosError {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        let error = unsafe { with_reader(r, None, |reader| reader.error().cloned()) };
        let text = error.map(|e| e.to_string()).unwrap_or_default();
        super::errors::error_new_from_bytes(text.as_bytes())
    })
}

/// Records `message` as the failure unless one is recorded.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_fail(r: i64, message: *const c_char) {
    ffi_entry!({
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, (), |reader| reader.fail(message)) };
    });
}

/// The current value as an integer within `min..=max`, for a field narrower
/// than `i64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_int(
    r: i64,
    expected: *const c_char,
    min: i64,
    max: i64,
) -> i64 {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        if let Some(v) = unsafe { with_reader(r, None, TypedReader::plain_int) }
            && (min..=max).contains(&v)
        {
            return v;
        }
        // SAFETY: `expected` is this shim's String argument.
        let expected = unsafe { text_arg(expected) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, 0, |reader| reader.read_int(expected, min, max)) }
    })
}

/// Steps out of the value the last step went into.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_leave(r: i64) {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, (), TypedReader::leave) };
    });
}

/// Whether the current value is `null` or absent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_is_null(r: i64) -> i8 {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        i8::from(unsafe { with_reader(r, true, |reader| reader.is_null()) })
    })
}

/// Records where each encoded key's value starts in the current object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_struct(r: i64, keys: *const c_char) {
    ffi_entry!({
        // SAFETY: `keys` is this shim's String argument.
        let keys = unsafe { text_arg(keys) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, (), |reader| reader.begin_struct(keys)) };
    });
}

/// Steps into the next member of the struct walk whose key names a field,
/// answering that field's declared index, or -1 past the last.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_next_field(r: i64) -> i64 {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, -1, next_field_index) }
    })
}

/// The declared index of the field the struct walk steps into next, or -1
/// past the last.
fn next_field_index(reader: &mut TypedReader) -> i64 {
    if !reader.next_field() {
        return -1;
    }
    i64::try_from(reader.field_index()).unwrap_or(-1)
}

/// The current value as an `i64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_i64(r: i64, message: *const c_char) -> i64 {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        if let Some(v) = unsafe { with_reader(r, None, TypedReader::plain_int) } {
            return v;
        }
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, 0, |reader| reader.read_i64(message)) }
    })
}

/// The current value as an `i128`: a number or a string of decimal digits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_i128(r: i64, message: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, 0, |reader| reader.read_wide(message, false)) }.cast_signed()
    })
}

/// The current value as a `u128`: a number or a string of decimal digits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_u128(r: i64, message: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, 0, |reader| reader.read_wide(message, true)) }.cast_signed()
    })
}

/// The current value as a `u64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_u64(r: i64, message: *const c_char) -> u64 {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        if let Some(v) = unsafe { with_reader(r, None, TypedReader::plain_int) }
            && let Ok(v) = u64::try_from(v)
        {
            return v;
        }
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, 0, |reader| reader.read_u64(message)) }
    })
}

/// The current value as an `f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_f64(r: i64, message: *const c_char) -> f64 {
    ffi_entry!({
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, 0.0, |reader| reader.read_f64(message)) }
    })
}

/// The current value as a `bool`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_bool(r: i64, message: *const c_char) -> i8 {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        if let Some(v) = unsafe { with_reader(r, None, TypedReader::plain_bool) } {
            return i8::from(v);
        }
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        i8::from(unsafe { with_reader(r, false, |reader| reader.read_bool(message)) })
    })
}

/// The current value as a `char`, its Unicode scalar value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_char(r: i64, message: *const c_char) -> i32 {
    ffi_entry!({
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        let c = unsafe { with_reader(r, '\0', |reader| reader.read_char(message)) };
        c as i32
    })
}

/// The current value as a String.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_str(r: i64, message: *const c_char) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        let plain = unsafe {
            with_reader(r, None, |reader| {
                reader.plain_str().map(super::string::alloc_text_cstring)
            })
        };
        if let Some(text) = plain {
            return text;
        }
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe {
            with_reader_or_else(
                r,
                || alloc_cstring(b""),
                |reader| alloc_cstring(reader.read_str(message).as_bytes()),
            )
        }
    })
}

/// The current value as a `json::Value`, `null` when it is absent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_json(r: i64) -> *mut GosJson {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        unsafe {
            with_reader_or_else(
                r,
                || super::json::json_raw_handle("null"),
                |reader| super::json::json_raw_handle(reader.raw_value()),
            )
        }
    })
}

/// Begins a walk of the current array.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_array(r: i64, message: *const c_char) {
    ffi_entry!({
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, (), |reader| reader.begin_array(message)) };
    });
}

/// Steps into the next element of the array walk, answering whether there is
/// one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_next_elem(r: i64) -> i8 {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        i8::from(unsafe { with_reader(r, false, TypedReader::next_elem) })
    })
}

/// Checks the current value is an array of exactly `len` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_tuple(
    r: i64,
    len: i64,
    not_array: *const c_char,
    wrong_len: *const c_char,
) {
    ffi_entry!({
        // SAFETY: `not_array` is this shim's String argument.
        let not_array = unsafe { text_arg(not_array) };
        // SAFETY: `wrong_len` is this shim's String argument.
        let wrong_len = unsafe { text_arg(wrong_len) };
        let len = usize::try_from(len).unwrap_or(0);
        // SAFETY: `r` is this shim's reader handle.
        unsafe {
            with_reader(r, (), |reader| {
                reader.begin_tuple(len, not_array, wrong_len);
            });
        }
    });
}

/// Steps into element `index` of the array or tuple just begun.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_elem(r: i64, index: i64) {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, (), |reader| reader.enter_elem(index_arg(index))) };
    });
}

/// Steps into element `index` of the current value, as `json::at` reads it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_at(r: i64, index: i64) {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, (), |reader| reader.enter_at(index_arg(index))) };
    });
}

/// Begins a walk of the current object, read as a map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_map(r: i64, message: *const c_char) {
    ffi_entry!({
        // SAFETY: `message` is this shim's String argument.
        let message = unsafe { text_arg(message) };
        // SAFETY: `r` is this shim's reader handle.
        unsafe { with_reader(r, (), |reader| reader.begin_map(message)) };
    });
}

/// Steps into the value of the next entry of the map walk, answering whether
/// there is one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_next_entry(r: i64) -> i8 {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        i8::from(unsafe { with_reader(r, false, TypedReader::next_entry) })
    })
}

/// The key of the map entry the walk stepped into.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_entry_key(r: i64) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `r` is this shim's reader handle.
        unsafe {
            with_reader_or_else(
                r,
                || alloc_cstring(b""),
                |reader| alloc_cstring(reader.entry_key().as_bytes()),
            )
        }
    })
}

/// Selects an enum variant, stepping into its payload when it has one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_enum(
    r: i64,
    variants: *const c_char,
    name: *const c_char,
    fallback: i64,
) -> i64 {
    ffi_entry!({
        // SAFETY: `variants` is this shim's String argument.
        let variants = unsafe { text_arg(variants) };
        // SAFETY: `name` is this shim's String argument.
        let name = unsafe { text_arg(name) };
        let fallback_index = usize::try_from(fallback).unwrap_or(0);
        // SAFETY: `r` is this shim's reader handle.
        let chosen = unsafe {
            with_reader(r, fallback_index, |reader| {
                reader.begin_enum(variants, name, fallback_index)
            })
        };
        i64::try_from(chosen).unwrap_or(fallback)
    })
}

/// Selects an internally tagged enum variant by the `tag` member of the
/// current object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_rd_tagged(
    r: i64,
    variants: *const c_char,
    tag: *const c_char,
    name: *const c_char,
    fallback: i64,
) -> i64 {
    ffi_entry!({
        // SAFETY: `variants` is this shim's String argument.
        let variants = unsafe { text_arg(variants) };
        // SAFETY: `tag` is this shim's String argument.
        let tag = unsafe { text_arg(tag) };
        // SAFETY: `name` is this shim's String argument.
        let name = unsafe { text_arg(name) };
        let fallback_index = usize::try_from(fallback).unwrap_or(0);
        // SAFETY: `r` is this shim's reader handle.
        let chosen = unsafe {
            with_reader(r, fallback_index, |reader| {
                reader.begin_tagged(variants, tag, name, fallback_index)
            })
        };
        i64::try_from(chosen).unwrap_or(fallback)
    })
}

/// Bytes a serde writer's buffer starts with, past the allocator's small size
/// classes: growing a large document from a few bytes would leave a partly
/// used page behind in each class it passes through, on every encode.
pub const SERDE_WRITER_CAPACITY: usize = 64 * 1024;

/// A writer's buffer holds its text after room for the header of the string
/// it becomes, so finishing it hands the buffer over instead of copying the
/// text out.
const WRITER_PREFIX: usize = super::string::BODY_PREFIX_BYTES;

/// Opens a writer.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_serde_wr_new() -> i64 {
    ffi_entry!({
        let mut bytes = Vec::<u8>::with_capacity(SERDE_WRITER_CAPACITY);
        bytes.resize(WRITER_PREFIX, 0);
        Box::into_raw(Box::new(SerdeWriter::with_bytes(bytes))) as i64
    })
}

/// The text a finished writer's buffer holds.
fn written(bytes: &[u8]) -> &[u8] {
    &bytes[WRITER_PREFIX..]
}

/// Releases a writer, answering the text written into it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_finish(w: i64) -> *mut c_char {
    ffi_entry!({
        if w == 0 {
            return alloc_cstring(b"");
        }
        // SAFETY: the handle is the address `gos_rt_serde_wr_new` leaked,
        // released once.
        let writer = unsafe { Box::from_raw(w as *mut SerdeWriter) };
        super::string::string_from_prefixed(writer.bytes)
    })
}

/// Releases a writer, answering its text laid out as `json::encode_pretty`
/// lays out a document.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_finish_pretty(w: i64) -> *mut c_char {
    ffi_entry!({
        if w == 0 {
            return alloc_cstring(b"");
        }
        // SAFETY: the handle is the address `gos_rt_serde_wr_new` leaked,
        // released once.
        let writer = unsafe { Box::from_raw(w as *mut SerdeWriter) };
        let compact = String::from_utf8_lossy(written(&writer.bytes));
        alloc_cstring(gossamer_core::json::typed::indent_text(&compact).as_bytes())
    })
}

/// Releases a writer a `json::encode` walk wrote, answering its text, or the
/// error for a float JSON has no number for: `Result<String, errors::Error>`.
///
/// # Safety
///
/// `w` is zero or a handle `gos_rt_serde_wr_new` answered, released once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_finish_json(w: i64) -> i128 {
    // SAFETY: the caller's contract.
    ffi_entry!({ unsafe { finish_json(w, false) } })
}

/// [`gos_rt_serde_wr_finish_json`], the text laid out as
/// `json::encode_pretty` lays out a document.
///
/// # Safety
///
/// As for [`gos_rt_serde_wr_finish_json`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_finish_json_pretty(w: i64) -> i128 {
    // SAFETY: the caller's contract.
    ffi_entry!({ unsafe { finish_json(w, true) } })
}

/// # Safety
///
/// `w` is zero or a handle `gos_rt_serde_wr_new` answered, released once.
unsafe fn finish_json(w: i64, pretty: bool) -> i128 {
    if w == 0 {
        return converted_result(Ok(String::new()));
    }
    // SAFETY: the handle is the address `gos_rt_serde_wr_new` leaked,
    // released once.
    let writer = unsafe { Box::from_raw(w as *mut SerdeWriter) };
    if let Some(value) = writer.non_finite {
        return converted_result(Err(non_finite_message(value)));
    }
    if pretty {
        let compact = String::from_utf8_lossy(written(&writer.bytes));
        return converted_result(Ok(gossamer_core::json::typed::indent_text(&compact)));
    }
    // The buffer the walk wrote is the answer's own storage. A `String` built
    // from raw bytes may hold text that is not UTF-8, which is mended in a
    // copy.
    match super::string::text_from_prefixed(writer.bytes) {
        Ok(text) => super::result::gos_rt_result_new(0, text as i64),
        Err(bytes) => {
            let mended = String::from_utf8_lossy(written(&bytes)).into_owned();
            converted_result(Ok(mended))
        }
    }
}

/// Appends the first `len` bytes of `text` as they are: punctuation and the
/// keys the compiler spelled, `len` being the literal's byte length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw(w: i64, text: *const c_char, len: i64) {
    ffi_entry!({
        // SAFETY: `text` is the compiler's literal, whose body holds at least
        // `len` bytes.
        let text = unsafe { literal(text, len) };
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer(w, |out| super::json_escape::append(out, text)) };
    });
}

/// Appends the literal `len` bytes at `text` name, then whatever `put` writes:
/// a member's key and its value in one call.
///
/// # Safety
///
/// `w` is a writer handle and `text` the compiler's literal holding `len`
/// bytes.
#[inline]
unsafe fn raw_then(w: i64, text: *const c_char, len: i64, put: impl FnOnce(&mut SerdeWriter)) {
    // SAFETY: this function's contract is the one the callee states.
    unsafe {
        raw_with(w, text, len, |writer, key| {
            super::json_escape::append(&mut writer.bytes, key);
            put(writer);
        });
    }
}

/// [`raw_then`] for a value whose own step writes the literal it is handed
/// before it, reserving once for both.
///
/// # Safety
///
/// As for [`raw_then`].
#[inline]
unsafe fn raw_with(
    w: i64,
    text: *const c_char,
    len: i64,
    put: impl FnOnce(&mut SerdeWriter, &[u8]),
) {
    ffi_entry!({
        // SAFETY: `text` and `len` name the literal (this function's contract).
        let key = unsafe { literal(text, len) };
        // SAFETY: `w` is a writer handle (this function's contract).
        unsafe { with_writer_state(w, |writer| put(writer, key)) };
    });
}

/// [`gos_rt_serde_wr_raw`] then [`gos_rt_serde_wr_i64`] in one call.
///
/// # Safety
///
/// As for both steps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw_i64(
    w: i64,
    text: *const c_char,
    len: i64,
    value: i64,
) {
    // SAFETY: the caller holds both steps' contracts.
    unsafe { raw_with(w, text, len, |writer, key| put::i64(writer, key, value)) };
}

/// [`gos_rt_serde_wr_raw`] then [`gos_rt_serde_wr_u64`] in one call.
///
/// # Safety
///
/// As for both steps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw_u64(
    w: i64,
    text: *const c_char,
    len: i64,
    value: u64,
) {
    // SAFETY: the caller holds both steps' contracts.
    unsafe { raw_with(w, text, len, |writer, key| put::u64(writer, key, value)) };
}

/// [`gos_rt_serde_wr_raw`] then [`gos_rt_serde_wr_f64`] in one call.
///
/// # Safety
///
/// As for both steps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw_f64(
    w: i64,
    text: *const c_char,
    len: i64,
    value: f64,
) {
    // SAFETY: the caller holds both steps' contracts.
    unsafe { raw_then(w, text, len, |writer| put::f64(writer, value)) };
}

/// [`gos_rt_serde_wr_raw`] then [`gos_rt_serde_wr_f64_tree`] in one call.
///
/// # Safety
///
/// As for both steps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw_f64_tree(
    w: i64,
    text: *const c_char,
    len: i64,
    value: f64,
) {
    // SAFETY: the caller holds both steps' contracts.
    unsafe { raw_then(w, text, len, |writer| put::f64_tree(writer, value)) };
}

/// [`gos_rt_serde_wr_raw`] then [`gos_rt_serde_wr_f32`] in one call.
///
/// # Safety
///
/// As for both steps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw_f32(
    w: i64,
    text: *const c_char,
    len: i64,
    value: f64,
) {
    // SAFETY: the caller holds both steps' contracts.
    unsafe { raw_then(w, text, len, |writer| put::f32(writer, value)) };
}

/// [`gos_rt_serde_wr_raw`] then [`gos_rt_serde_wr_f32_tree`] in one call.
///
/// # Safety
///
/// As for both steps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw_f32_tree(
    w: i64,
    text: *const c_char,
    len: i64,
    value: f64,
) {
    // SAFETY: the caller holds both steps' contracts.
    unsafe { raw_then(w, text, len, |writer| put::f32_tree(writer, value)) };
}

/// [`gos_rt_serde_wr_raw`] then [`gos_rt_serde_wr_bool`] in one call.
///
/// # Safety
///
/// As for both steps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw_bool(
    w: i64,
    text: *const c_char,
    len: i64,
    value: i32,
) {
    // SAFETY: the caller holds both steps' contracts.
    unsafe { raw_then(w, text, len, |writer| put::bool(writer, value)) };
}

/// [`gos_rt_serde_wr_raw`] then [`gos_rt_serde_wr_char`] in one call.
///
/// # Safety
///
/// As for both steps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw_char(
    w: i64,
    text: *const c_char,
    len: i64,
    value: i32,
) {
    // SAFETY: the caller holds both steps' contracts.
    unsafe { raw_then(w, text, len, |writer| put::char(writer, value)) };
}

/// [`gos_rt_serde_wr_raw`] then [`gos_rt_serde_wr_str`] in one call.
///
/// # Safety
///
/// As for both steps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_raw_str(
    w: i64,
    text: *const c_char,
    len: i64,
    value: *const c_char,
) {
    // SAFETY: `value` is this shim's String argument, null or live.
    let bytes = unsafe { string_bytes(value) };
    // SAFETY: the caller holds both steps' contracts.
    unsafe { raw_with(w, text, len, |writer, key| put::str(writer, key, bytes)) };
}

/// The most bytes a row's value writes without making room for itself: a
/// number with its sign, or a list's brackets.
const ROW_VALUE_BYTES: usize = 24;

/// Writes the members a row plan names, their values in `values`.
///
/// A plan is a sequence of pieces, each a kind byte, a byte one more than the
/// length of the text that follows, and that text: the literal written before
/// the value. The kinds are the `gossamer_abi::row` constants. The value of a
/// piece is the next word of `values`, which `row::TEXT` does not take.
///
/// # Safety
///
/// `plan` is the compiler's: whole pieces, followed in the same literal by
/// [`Cursor::BLOCK`](super::json_escape::Cursor::BLOCK) bytes more. Each word of `values` holds what its piece's
/// kind says, a pointer being null or live for the call.
#[inline]
unsafe fn write_row(writer: &mut SerdeWriter, plan: &[u8], values: &[i64]) {
    use super::json_escape::Cursor;
    use gossamer_abi::row;

    let mut non_finite = None;
    let mut cursor = Cursor::new(
        &mut writer.bytes,
        plan.len() + values.len() * ROW_VALUE_BYTES,
    );
    let mut value = values.as_ptr();
    let mut piece = plan.as_ptr();
    let end = plan.as_ptr_range().end;
    while piece < end {
        // SAFETY: the plan is whole pieces, a block past each piece's text is
        // in the same literal, and a value piece has its word (this
        // function's contract).
        let (kind, word) = unsafe {
            let kind = piece.read();
            let length = usize::from(piece.add(1).read()) - 1;
            cursor.key(piece.add(2), length);
            piece = piece.add(2 + length);
            if kind == row::TEXT {
                continue;
            }
            let word = value.read();
            value = value.add(1);
            (kind, word)
        };
        match kind {
            row::I64 => cursor.i64(word),
            row::STR => {
                let body = std::ptr::with_exposed_provenance(word as usize);
                // SAFETY: the word is a `String` body, null or live (this
                // function's contract).
                cursor.quoted(unsafe { string_bytes(body) });
            }
            row::BOOL => cursor.bool(word & 0xff != 0),
            row::U64 => cursor.u64(word.cast_unsigned()),
            row::STRS => {
                cursor.byte(b'[');
                // SAFETY: the word is a `Vec<String>`, null or live (this
                // function's contract).
                let list = unsafe {
                    super::vec::StrVecView::of(std::ptr::with_exposed_provenance(word as usize))
                };
                for (i, text) in list.iter().flat_map(|list| list.iter()).enumerate() {
                    if i > 0 {
                        cursor.separator();
                    }
                    cursor.quoted(text);
                }
                cursor.byte(b']');
            }
            row::F64_TREE | row::F32_TREE => {
                let mut value = f64::from_bits(word.cast_unsigned());
                if kind == row::F32_TREE {
                    value = crate::builtins::f32_as_decimal_double(value);
                }
                if !value.is_finite() {
                    non_finite = non_finite.or(Some(value));
                }
                cursor.with_buffer(|out| crate::builtins::write_json_tree_float(out, value));
            }
            other => unreachable!("row plan kind {other}"),
        }
    }
    drop(cursor);
    if let Some(value) = non_finite {
        writer.note_float(value);
    }
}

/// Runs [`write_row`] on the writer `w` names, for the plan of `len` bytes at
/// `plan`.
///
/// # Safety
///
/// `w` is a writer handle; `plan`, `len`, and `values` are as [`write_row`]
/// takes them.
#[inline]
unsafe fn row_of(w: i64, plan: *const c_char, len: i64, values: &[i64]) {
    ffi_entry!({
        // SAFETY: `plan` and `len` name the plan (this function's contract).
        let plan = unsafe { literal(plan, len) };
        // SAFETY: `w` is a writer handle, and the plan and the values belong
        // together (this function's contract).
        unsafe { with_writer_state(w, |writer| write_row(writer, plan, values)) };
    });
}

/// Appends the members a plan names, four values at most.
///
/// # Safety
///
/// `w` is a writer handle, and the plan and values are as `write_row` takes
/// them; the words past the plan's own are not read.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_row4(
    w: i64,
    plan: *const c_char,
    len: i64,
    a: i64,
    b: i64,
    c: i64,
    d: i64,
) {
    // SAFETY: the caller's contract.
    unsafe { row_of(w, plan, len, &[a, b, c, d]) };
}

/// [`gos_rt_serde_wr_row4`] for eight values at most.
///
/// # Safety
///
/// As for [`gos_rt_serde_wr_row4`].
#[unsafe(no_mangle)]
#[allow(
    clippy::too_many_arguments,
    reason = "a row's values cross the C ABI one word each"
)]
pub unsafe extern "C" fn gos_rt_serde_wr_row8(
    w: i64,
    plan: *const c_char,
    len: i64,
    a: i64,
    b: i64,
    c: i64,
    d: i64,
    e: i64,
    f: i64,
    g: i64,
    h: i64,
) {
    // SAFETY: the caller's contract.
    unsafe { row_of(w, plan, len, &[a, b, c, d, e, f, g, h]) };
}

/// [`gos_rt_serde_wr_row4`] for twelve values at most.
///
/// # Safety
///
/// As for [`gos_rt_serde_wr_row4`].
#[unsafe(no_mangle)]
#[allow(
    clippy::too_many_arguments,
    reason = "a row's values cross the C ABI one word each"
)]
pub unsafe extern "C" fn gos_rt_serde_wr_row12(
    w: i64,
    plan: *const c_char,
    len: i64,
    a: i64,
    b: i64,
    c: i64,
    d: i64,
    e: i64,
    f: i64,
    g: i64,
    h: i64,
    i: i64,
    j: i64,
    k: i64,
    l: i64,
) {
    // SAFETY: the caller's contract.
    unsafe { row_of(w, plan, len, &[a, b, c, d, e, f, g, h, i, j, k, l]) };
}

/// Appends a `String` the walk computed, as it is.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_text(w: i64, text: *const c_char) {
    ffi_entry!({
        // SAFETY: `text` is this shim's String argument, null or live.
        let text = unsafe { gos_str_arg_bytes(text) };
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer(w, |out| super::json_escape::append(out, text)) };
    });
}

/// Begins a walk of a `String`-keyed map's members in key byte order,
/// answering how many it has. [`gos_rt_serde_wr_map_entry`] reads each and
/// [`gos_rt_serde_wr_map_end`] ends the walk.
///
/// # Safety
///
/// `w` is a live writer handle and `m` a null or live map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_map_begin(w: i64, m: *const super::map::GosMap) -> i64 {
    ffi_entry!({
        let mut count = 0;
        // SAFETY: `w` is this shim's writer handle and `m` its map, null or live.
        unsafe {
            with_writer_state(w, |writer| {
                count = super::map::with_str_keys(m, |keys| writer.begin_map(keys));
            });
        }
        i64::try_from(count).unwrap_or(0)
    })
}

/// The member at `index` of the map walk [`gos_rt_serde_wr_map_begin`]
/// began over `m`: its value as `m.get(key)` answers it, after writing the
/// member's key and `:`. A key the map no longer holds answers `None` and
/// writes nothing.
///
/// # Safety
///
/// `w` is a live writer handle and `m` the live map its walk began over.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_map_entry(
    w: i64,
    m: *const super::map::GosMap,
    index: i64,
) -> i128 {
    ffi_entry!({
        let mut value = None;
        if !m.is_null() {
            let index = index_arg(index);
            // SAFETY: `w` is this shim's writer handle and `m`, non-null (checked
            // above), the live map its walk began over.
            unsafe {
                with_writer_state(w, |writer| {
                    value = super::map::map_get_str_value(&*m, writer.map_key(index));
                    if value.is_some() {
                        writer.write_map_key(index);
                    }
                });
            }
        }
        match value {
            Some(word) => super::result::gos_rt_result_new(0, word),
            None => super::result::gos_rt_result_new(1, 0),
        }
    })
}

/// Ends the map walk [`gos_rt_serde_wr_map_begin`] began last.
///
/// # Safety
///
/// `w` is a live writer handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_map_end(w: i64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, SerdeWriter::end_map) };
    });
}

/// Releases a writer, answering its JSON text as YAML, members in the order
/// the walk wrote them: `Result<String, errors::Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_finish_yaml(w: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle, released here.
        let text = unsafe { take_writer(w) };
        converted_result(crate::codec::json_convert::to_yaml(
            &text,
            crate::codec::json_convert::Members::AsWritten,
        ))
    })
}

/// Releases a writer, answering its JSON text as TOML, members in the order
/// the walk wrote them: `Result<String, errors::Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_finish_toml(w: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle, released here.
        let text = unsafe { take_writer(w) };
        converted_result(crate::codec::json_convert::to_toml(
            &text,
            crate::codec::json_convert::Members::AsWritten,
        ))
    })
}

/// The text a writer holds, releasing the writer.
///
/// # Safety
///
/// `w` is zero or a handle `gos_rt_serde_wr_new` answered, released once.
unsafe fn take_writer(w: i64) -> String {
    if w == 0 {
        return String::new();
    }
    // SAFETY: the caller's contract.
    let writer = unsafe { Box::from_raw(w as *mut SerdeWriter) };
    String::from_utf8_lossy(written(&writer.bytes)).into_owned()
}

/// A conversion's text as `Ok`, or its message as an `Err`.
fn converted_result(converted: Result<String, String>) -> i128 {
    match converted {
        Ok(text) => super::result::gos_rt_result_new(0, alloc_cstring(text.as_bytes()) as i64),
        Err(message) => super::result::gos_rt_result_new(
            1,
            super::errors::error_new_from_bytes(message.as_bytes()) as i64,
        ),
    }
}

/// Appends an object member's key text, after a `,` unless the member is the
/// object's first.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_key(w: i64, text: *const c_char) {
    ffi_entry!({
        // SAFETY: `text` is this shim's String argument.
        let text = unsafe { super::string::gos_str_arg_bytes(text) };
        // SAFETY: `w` is this shim's writer handle.
        unsafe {
            with_writer(w, |out| {
                gossamer_core::json::typed::write_key(out, text);
            });
        };
    });
}

/// Appends the `,` that separates element `index` from the one before it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_sep(w: i64, index: i64) {
    ffi_entry!({
        if index > 0 {
            // SAFETY: `w` is this shim's writer handle.
            unsafe { with_writer(w, |out| out.push(b',')) };
        }
    });
}

/// Appends an integer as `{}` renders it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_i64(w: i64, value: i64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, |writer| put::i64(writer, b"", value)) };
    });
}

/// Appends an `i128`, passed as its low and high words: a number when it
/// fits 64 bits, else a string of its digits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_i128(w: i64, low: i64, high: i64) {
    ffi_entry!({
        let bits = super::concat::wide_from_words(low.cast_unsigned(), high.cast_unsigned());
        let text = typed::wide_json_text(bits, false);
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer(w, |out| out.extend_from_slice(text.as_bytes())) };
    });
}

/// Appends a `u128`, passed as its low and high words: a number when it
/// fits 64 bits, else a string of its digits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_u128(w: i64, low: i64, high: i64) {
    ffi_entry!({
        let bits = super::concat::wide_from_words(low.cast_unsigned(), high.cast_unsigned());
        let text = typed::wide_json_text(bits, true);
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer(w, |out| out.extend_from_slice(text.as_bytes())) };
    });
}

/// Appends an unsigned integer as `{}` renders it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_u64(w: i64, value: u64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, |writer| put::u64(writer, b"", value)) };
    });
}

/// Appends an `f64` as `{}` renders it, or `null` for NaN or an infinity.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_f64(w: i64, value: f64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, |writer| put::f64(writer, value)) };
    });
}

/// Appends an `f32`, carried widened, as `{}` renders it, or `null` for NaN
/// or an infinity.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_f32(w: i64, value: f64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, |writer| put::f32(writer, value)) };
    });
}

/// Appends an `f64` as a `json::Value` tree writes it, the spelling
/// `json::encode` gives every float.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_f64_tree(w: i64, value: f64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, |writer| put::f64_tree(writer, value)) };
    });
}

/// Appends an `f32`, carried widened, as a `json::Value` tree writes it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_f32_tree(w: i64, value: f64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, |writer| put::f32_tree(writer, value)) };
    });
}

/// Appends `true` or `false`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_bool(w: i64, value: i32) {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, |writer| put::bool(writer, value)) };
    });
}

/// Appends a `char` as the one-character string `json::encode` writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_char(w: i64, value: i32) {
    ffi_entry!({
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, |writer| put::char(writer, value)) };
    });
}

/// Appends a String as `json::encode` writes one: quoted, escaped, and
/// HTML-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_str(w: i64, text: *const c_char) {
    ffi_entry!({
        // SAFETY: `text` is this shim's String argument, null or live.
        let bytes = unsafe { string_bytes(text) };
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer_state(w, |writer| put::str(writer, b"", bytes)) };
    });
}

/// Appends a `json::Value` as `json::render` writes it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_serde_wr_json(w: i64, value: *const GosJson) {
    ffi_entry!({
        let rendered = if value.is_null() {
            b"null".to_vec()
        } else {
            // SAFETY: `value` is this shim's JSON argument, non-null and live.
            super::json::render_json_bytes(unsafe { &*value }, false)
        };
        // SAFETY: `w` is this shim's writer handle.
        unsafe { with_writer(w, |out| out.extend_from_slice(&rendered)) };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_fallback_is_constructed_only_for_a_missing_handle() {
        let calls = std::cell::Cell::new(0);
        let fallback = || {
            calls.set(calls.get() + 1);
            String::from("fallback")
        };
        let mut reader = TypedReader::over(ReaderText::Owned("42".to_owned()));
        let handle = (&raw mut reader) as i64;
        // SAFETY: the stack reader stays live and exclusively borrowed for this call.
        let value = unsafe {
            with_reader_or_else(handle, fallback, |reader| reader.raw_value().to_owned())
        };
        assert_eq!(value, "42");
        assert_eq!(
            calls.get(),
            0,
            "live readers must not allocate unused fallbacks"
        );
        // SAFETY: zero denotes a missing reader.
        let value = unsafe { with_reader_or_else(0, fallback, |_| panic!("missing reader")) };
        assert_eq!(value, "fallback");
        assert_eq!(calls.get(), 1);
    }

    /// A plan of `pieces`, followed by the padding its literal carries.
    fn plan_of(pieces: &[(u8, &str)]) -> (Vec<u8>, usize) {
        let mut plan = Vec::new();
        for (kind, text) in pieces {
            plan.push(*kind);
            plan.push(u8::try_from(text.len() + 1).expect("a short text"));
            plan.extend_from_slice(text.as_bytes());
        }
        let len = plan.len();
        plan.resize(len + gossamer_abi::row::PADDING, b' ');
        (plan, len)
    }

    #[test]
    fn a_row_writes_each_kind_of_member_after_its_text() {
        use gossamer_abi::row;
        let (plan, len) = plan_of(&[
            (row::I64, "{\"a\":"),
            (row::U64, ",\"b\":"),
            (row::BOOL, ",\"c\":"),
            (row::STR, ",\"d\":"),
            (row::STRS, ",\"e\":"),
            (row::TEXT, "}"),
        ]);
        let text = crate::c_abi::alloc_cstring(b"q\"\n");
        let mut writer = SerdeWriter::with_bytes(b"[".to_vec());
        let values = [i64::MIN, -1, 1, text.expose_provenance() as i64, 0];
        // SAFETY: the plan is whole pieces with its padding, and each word is
        // of its piece's kind: a live string, and a null list.
        unsafe { write_row(&mut writer, &plan[..len], &values) };
        assert_eq!(
            String::from_utf8(writer.bytes).expect("text"),
            r#"[{"a":-9223372036854775808,"b":18446744073709551615,"c":true,"d":"q\"\n","e":[]}"#
        );
        // SAFETY: this test holds the string's one share.
        unsafe { crate::c_abi::gos_rt_str_free(text) };
    }

    #[test]
    fn a_long_text_in_a_row_leaves_room_for_the_pieces_after_it() {
        use gossamer_abi::row;
        let long_key = "k".repeat(row::MAX_TEXT);
        let (plan, len) = plan_of(&[
            (row::STR, ""),
            (row::I64, &long_key),
            (row::TEXT, &long_key),
        ]);
        for size in [0, 1, 31, 32, 33, 4096, 100_000] {
            let body = "x".repeat(size);
            let text = crate::c_abi::alloc_cstring(body.as_bytes());
            let mut writer = SerdeWriter::with_bytes(Vec::new());
            // SAFETY: as above: a live string and an integer.
            unsafe {
                write_row(
                    &mut writer,
                    &plan[..len],
                    &[text.expose_provenance() as i64, 7],
                );
                crate::c_abi::gos_rt_str_free(text);
            }
            let want = format!("\"{body}\"{long_key}7{long_key}");
            assert!(writer.bytes == want.as_bytes(), "{size}");
        }
    }
}
