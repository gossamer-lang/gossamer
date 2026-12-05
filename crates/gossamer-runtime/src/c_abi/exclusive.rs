//! Exclusive access to a vector while a call holds `&mut` to one of its
//! elements (`f(&mut grid[i], ..)`).
//!
//! The call marks the vector before it starts and clears the mark when it
//! ends, on every exit, by the key the mark answered: the vector the
//! binding names may be replaced by the time the call returns (a write-back
//! after it). A closure that can reach the vector checks the mark
//! when it runs: one that runs during such a call stops the program, so a
//! write through the element never meets the vector changed under it. A
//! vector is known by its header's address on the compiled tiers and by its
//! value's address on the VM; the mark lives only as long as the call.

use std::os::raw::c_char;
use std::sync::atomic::{AtomicUsize, Ordering};

use rustc_hash::FxHashMap;

/// How many marks are set, so a check finds none without taking the lock.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Marked vectors by address, with how many calls hold each.
static HELD: parking_lot::Mutex<Option<FxHashMap<usize, usize>>> = parking_lot::Mutex::new(None);

/// Marks the vector at `key` held by one more call.
pub fn begin(key: usize) {
    if key == 0 {
        return;
    }
    *HELD
        .lock()
        .get_or_insert_with(FxHashMap::default)
        .entry(key)
        .or_insert(0) += 1;
    ACTIVE.fetch_add(1, Ordering::Release);
}

/// Clears one call's mark on the vector at `key`.
pub fn end(key: usize) {
    if key == 0 {
        return;
    }
    let mut held = HELD.lock();
    let Some(counts) = held.as_mut() else {
        return;
    };
    let Some(count) = counts.get_mut(&key) else {
        return;
    };
    *count -= 1;
    if *count == 0 {
        counts.remove(&key);
    }
    ACTIVE.fetch_sub(1, Ordering::Release);
}

/// Whether a call holds an element of the vector at `key`.
#[must_use]
pub fn is_held(key: usize) -> bool {
    if key == 0 || ACTIVE.load(Ordering::Acquire) == 0 {
        return false;
    }
    HELD.lock()
        .as_ref()
        .is_some_and(|counts| counts.contains_key(&key))
}

/// The message a use of `name` during such a call stops the program with.
#[must_use]
pub fn conflict_message(name: &str) -> String {
    format!(
        "overlapping access to `{name}`: a call holds `&mut` to one of its elements, \
         so nothing else may use `{name}` until that call returns (GT0153)"
    )
}

/// Marks the vector `v` while a call holds `&mut` to one of its elements,
/// answering the key [`gos_rt_vec_excl_end`] clears.
///
/// # Safety
///
/// `v` is null or a live vector.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_excl_begin(v: *const super::vec::GosVec) -> i64 {
    begin(v as usize);
    v as usize as i64
}

/// Clears the mark [`gos_rt_vec_excl_begin`] set under `key`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_vec_excl_end(key: i64) {
    end(key as usize);
}

/// Stops the program when a call holds an element of `v`, which a closure
/// reaching `v` by the name `name` is about to use.
///
/// # Safety
///
/// `v` is null or a live vector, and `name` a live string.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_excl_check(
    v: *const super::vec::GosVec,
    name: *const c_char,
) {
    if !is_held(v as usize) {
        return;
    }
    // SAFETY: `name` is this shim's String argument.
    let name = unsafe { super::string::gos_str_arg_text(name) };
    super::panic::panic_text(&conflict_message(name));
}

#[cfg(test)]
mod tests {
    use super::{begin, end, is_held};

    #[test]
    fn a_mark_holds_until_every_call_holding_it_ends() {
        let block = [0u8; 16];
        let key = std::ptr::from_ref(&block) as usize;
        assert!(!is_held(key));
        begin(key);
        begin(key);
        assert!(is_held(key));
        end(key);
        assert!(is_held(key));
        end(key);
        assert!(!is_held(key));
        end(key);
        assert!(!is_held(key));
    }
}
