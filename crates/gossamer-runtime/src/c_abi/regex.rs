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
// regex module - wraps the host `regex` crate with a c-ABI shim.
// Patterns compile lazily via `gos_rt_regex_compile`; matches /
// captures / replacements operate on `*const Regex` handles
// returned to user code as opaque `*mut GosRegex`.
// ---------------------------------------------------------------

/// A compiled pattern, held in a counted node: compiled code shares it like
/// any value, and its last release drops the compiled program.
#[repr(transparent)]
pub struct GosRegex {
    inner: ::regex::Regex,
}

super::rc::managed_handle!(GosRegex);

/// Slot layout of `gos_rt_regex_find_all` elements: 24-byte
/// `(start i64, end i64, text String)` tuples - the owned match text
/// lives at word 2, unconditionally.
static FIND_ALL_SLOT_CHILDREN: crate::c_abi::vec::SlotLayout<1> =
    crate::c_abi::vec::SlotLayout::new([crate::c_abi::vec::VecSlotChild::new(
        -1,
        0,
        2,
        crate::c_abi::vec::vec_elem_kind::STRING,
    )]);

/// Slot layout of the capture-group vecs (`gos_rt_regex_captures` /
/// `gos_rt_regex_captures_all` inner rows): 16-byte by-value
/// `Option<String>` slots - the owned group text at word 1 is live
/// only when the discriminant word 0 reads `0` (Some).
static CAPTURE_SLOT_CHILDREN: crate::c_abi::vec::SlotLayout<1> =
    crate::c_abi::vec::SlotLayout::new([crate::c_abi::vec::VecSlotChild::new(
        0,
        0,
        1,
        crate::c_abi::vec::vec_elem_kind::STRING,
    )]);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_compile(pat: *const c_char) -> *mut GosRegex {
    ffi_entry!({
        if pat.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `pat` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(pat) };
        match ::regex::Regex::new(s) {
            Ok(re) => super::rc::alloc_managed(GosRegex { inner: re }),
            Err(_) => std::ptr::null_mut(),
        }
    })
}

/// `regex::compile(pattern) -> Result<Pattern, String>`. Ok payload
/// is the `*mut GosRegex` handle; Err payload is the diagnostic
/// string, formatted identically to the VM tier's
/// `regex_std::RegexError::InvalidPattern` so all tiers print the
/// same message.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_compile_result(pat: *const c_char) -> i128 {
    ffi_entry!({
        if pat.is_null() {
            let err = crate::c_abi::errors::error_new_from_bytes(
                b"regex: invalid pattern ``: null pattern",
            );
            return gos_rt_result_new(1, err as i64);
        }
        // SAFETY: `pat` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(pat) };
        match ::regex::Regex::new(s) {
            Ok(re) => {
                let handle = super::rc::alloc_managed(GosRegex { inner: re });
                gos_rt_result_new(0, handle as i64)
            }
            Err(e) => {
                let msg = format!("regex: invalid pattern `{s}`: {e}");
                let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
                gos_rt_result_new(1, err as i64)
            }
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_is_match(re: *const GosRegex, text: *const c_char) -> i64 {
    ffi_entry!({
        if re.is_null() || text.is_null() {
            return 0;
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        i64::from(unsafe { (*re).inner.is_match(s) })
    })
}

/// Counts the non-overlapping matches without building them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_count(re: *const GosRegex, text: *const c_char) -> i64 {
    ffi_entry!({
        if re.is_null() || text.is_null() {
            return 0;
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        i64::try_from(unsafe { (*re).inner.find_iter(s).count() }).unwrap_or(i64::MAX)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_find(
    re: *const GosRegex,
    text: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        if re.is_null() || text.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        match unsafe { (*re).inner.find(s) } {
            // SAFETY: `text` is this shim's non-null string (checked above), and the match is
            // text copied from within its content.
            Some(m) => unsafe {
                crate::c_abi::string::alloc_slice_cstring(text, m.as_str().as_bytes())
            },
            None => alloc_cstring(b""),
        }
    })
}

/// Layout of a `(i64, i64, String)` match, whose text is the counted word.
static MATCH_META: [i64; 5] = [
    gossamer_abi::rc::RC_KIND_STRUCT,
    1,
    0,
    1,
    (gossamer_abi::rc::RC_CHILD_RC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | 2,
];

/// Returns `Option<(start, end, text)>` as a `*mut GosResult`.
/// disc=0 → Some, disc=1 → None. The payload is a heap-allocated
/// `{start: i64, end: i64, text: *mut c_char}` triple.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_find_opt(re: *const GosRegex, text: *const c_char) -> i128 {
    ffi_entry!({
        if re.is_null() || text.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        match unsafe { (*re).inner.find(s) } {
            None => gos_rt_result_new(1, 0),
            Some(m) => {
                // SAFETY: `text` is this shim's non-null string (checked above), and the match is
                // text copied from within its content.
                let cstr = unsafe {
                    crate::c_abi::string::alloc_slice_cstring(text, m.as_str().as_bytes())
                };
                let words = [m.start() as i64, m.end() as i64, cstr as i64];
                let triple = crate::c_abi::rc::counted_words(&words, &MATCH_META);
                if triple.is_null() {
                    return gos_rt_result_new(1, 0);
                }
                gos_rt_result_new(0, triple as i64)
            }
        }
    })
}

/// Returns `Option<Vec<String>>` as a `*mut GosResult`.
/// disc=0 → Some(captures), disc=1 → None. Group 0 = full match.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_captures(re: *const GosRegex, text: *const c_char) -> i128 {
    ffi_entry!({
        if re.is_null() || text.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        match unsafe { (*re).inner.captures(s) } {
            None => gos_rt_result_new(1, 0),
            Some(caps) => {
                // `Option<String>` is the 2-word by-value `i128` (16-byte)
                // representation, so the inner Vec stores 16-byte elements.
                let inner = gos_rt_vec_new(16);
                for i in 0..caps.len() {
                    let opt: i128 = match caps.get(i) {
                        // SAFETY: `text` is this shim's non-null string (checked above), and the
                        // capture is text copied from within its content.
                        Some(m) => gos_rt_result_new(0, unsafe {
                            crate::c_abi::string::alloc_slice_cstring(text, m.as_str().as_bytes())
                        } as i64),
                        None => gos_rt_result_new(1, 0),
                    };
                    // SAFETY: `inner` is the fresh vec of 16-byte elements made above, or null,
                    // which `gos_rt_vec_push` accepts, and `opt` is one element.
                    unsafe { gos_rt_vec_push(inner, std::ptr::addr_of!(opt).cast::<u8>()) };
                }
                // Tagged after the pushes: the vec owns the fresh group
                // strings, so `gos_rt_vec_free` reclaims them even when
                // the consumer never iterates every slot.
                // SAFETY: `inner` is the live vec built above.
                unsafe { crate::c_abi::vec::vec_set_slot_children(inner, &CAPTURE_SLOT_CHILDREN) };
                gos_rt_result_new(0, inner as i64)
            }
        }
    })
}

/// Finds every non-overlapping match of `re` in `text` and returns
/// a `Vec<String>` of the matched substrings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_find_all(
    re: *const GosRegex,
    text: *const c_char,
) -> *mut GosVec {
    ffi_entry!({
        // Each element is a 24-byte `(i64 start, i64 end, *c_char text)`
        // tuple. The previous 8-byte-per-element shape only stored the
        // matched text, leaving `hit.0` / `hit.1` reading garbage and
        // `hit.2` indexing past the end of the buffer (which the
        // example then printed as an empty string).
        let vec = gos_rt_vec_new(24);
        if re.is_null() || text.is_null() {
            return vec;
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        for m in unsafe { (*re).inner.find_iter(s) } {
            let cstr =
                // SAFETY: `text` is this shim's non-null string (checked above), and the match is
                // text copied from within its content.
                unsafe { crate::c_abi::string::alloc_slice_cstring(text, m.as_str().as_bytes()) };
            #[repr(C)]
            struct Tup {
                start: i64,
                end: i64,
                text: i64,
            }
            let entry = Tup {
                start: m.start() as i64,
                end: m.end() as i64,
                text: cstr as i64,
            };
            // SAFETY: `vec` is the fresh vec of 24-byte elements made above, or null, which
            // `gos_rt_vec_push` accepts, and `entry` is one element.
            unsafe {
                gos_rt_vec_push(vec, std::ptr::addr_of!(entry).cast::<u8>());
            }
        }
        // Tagged after the pushes: the vec owns the fresh match-text
        // strings; `gos_rt_vec_free` reclaims unvisited slots (the
        // early-`break` path) instead of leaking them.
        // SAFETY: `vec` is the live vec built above.
        unsafe { crate::c_abi::vec::vec_set_slot_children(vec, &FIND_ALL_SLOT_CHILDREN) };
        vec
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_replace_all(
    re: *const GosRegex,
    text: *const c_char,
    repl: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        if re.is_null() || text.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        let r = if repl.is_null() {
            ""
        } else {
            // SAFETY: `repl` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_text(repl) }
        };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        alloc_cstring(unsafe { (*re).inner.replace_all(s, r) }.as_bytes())
    })
}

/// Replaces only the first match of `re` in `text` with `repl`.
/// Companion to [`gos_rt_regex_replace_all`] - separate symbol so
/// the codegen dispatch tables can pick the right semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_replace(
    re: *const GosRegex,
    text: *const c_char,
    repl: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        if re.is_null() || text.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        let r = if repl.is_null() {
            ""
        } else {
            // SAFETY: `repl` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_text(repl) }
        };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        alloc_cstring(unsafe { (*re).inner.replace(s, r) }.as_bytes())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_split(
    re: *const GosRegex,
    text: *const c_char,
) -> *mut GosVec {
    ffi_entry!({
        // STRING-typed so `gos_rt_vec_free` deep-frees each owned piece
        // (consumer loops borrow the slot strings; see the unicode
        // `alloc_string_vec` template).
        let vec = {
            crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::STRING)
        };
        if re.is_null() || text.is_null() {
            return vec;
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        for piece in unsafe { (*re).inner.split(s) } {
            // SAFETY: `text` is this shim's non-null string (checked above), and the piece is
            // text copied from within its content.
            let cstr = unsafe { crate::c_abi::string::alloc_slice_cstring(text, piece.as_bytes()) };
            let ptr_val = cstr as i64;
            // SAFETY: `vec` is the fresh vec made above, or null, which `gos_rt_vec_push`
            // accepts, and `ptr_val` is one 8-byte element.
            unsafe {
                gos_rt_vec_push(vec, std::ptr::addr_of!(ptr_val).cast::<u8>());
            }
        }
        vec
    })
}

/// Returns `Vec<Vec<*c_char>>` - outer Vec has one entry per
/// match, inner Vec has one entry per group (group 0 = full
/// match, group 1+ = sub-captures). Missing groups are NULL
/// (which user code can pattern-match as `Option::None` because
/// the runtime treats null pointers as the zero discriminant).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_regex_captures_all(
    re: *const GosRegex,
    text: *const c_char,
) -> *mut GosVec {
    ffi_entry!({
        // VEC-typed outer: freeing it recursively frees each inner row,
        // whose own slot meta then reclaims the Some-group strings.
        let outer =
            { crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::VEC) };
        if re.is_null() || text.is_null() {
            return outer;
        }
        // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { crate::c_abi::gos_str_arg_text(text) };
        // SAFETY: `re` is a handle from compiled code, checked non-null above and live for the whole call.
        for caps in unsafe { (*re).inner.captures_iter(s) } {
            // Each group is an `Option<String>` - the 2-word by-value `i128`
            // (16-byte) representation, so the inner Vec stores 16-byte
            // elements (disc 0 = Some, disc 1 = None).
            let inner = gos_rt_vec_new(16);
            for i in 0..caps.len() {
                let opt: i128 = match caps.get(i) {
                    // SAFETY: `text` is this shim's non-null string (checked above), and the
                    // capture is text copied from within its content.
                    Some(m) => gos_rt_result_new(0, unsafe {
                        crate::c_abi::string::alloc_slice_cstring(text, m.as_str().as_bytes())
                    } as i64),
                    None => gos_rt_result_new(1, 0),
                };
                // SAFETY: `inner` is the fresh vec of 16-byte elements made above, or null, which
                // `gos_rt_vec_push` accepts, and `opt` is one element.
                unsafe {
                    gos_rt_vec_push(inner, std::ptr::addr_of!(opt).cast::<u8>());
                }
            }
            // SAFETY: `inner` is the live vec built above.
            unsafe { crate::c_abi::vec::vec_set_slot_children(inner, &CAPTURE_SLOT_CHILDREN) };
            let inner_val = inner as i64;
            // SAFETY: `outer` is the fresh vec made above, or null, which `gos_rt_vec_push`
            // accepts, and `inner_val` is one 8-byte element.
            unsafe {
                gos_rt_vec_push(outer, std::ptr::addr_of!(inner_val).cast::<u8>());
            }
        }
        outer
    })
}
