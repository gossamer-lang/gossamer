#![allow(clippy::missing_safety_doc)]

//! The `cmp` and `eq` a program's types write for themselves, as a comparison
//! that walks a description reaches them.
//!
//! A [`gossamer_abi::DESC_DECLARED`] entry names its type by a number worked
//! out from the type's name. Compiled code records the type's functions under
//! that number before the first comparison that needs them.

use std::cmp::Ordering;
use std::hash::BuildHasherDefault;
use std::sync::atomic::{AtomicPtr, Ordering as Atomic};

use crate::c_abi::slot_key::UserCmp;

/// The functions one type writes, `None` for the one it leaves out.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Declared {
    /// Orders two values: below, at, or above zero.
    pub(crate) cmp: Option<UserCmp>,
    /// Returns zero for two equal values.
    pub(crate) eq: Option<UserCmp>,
}

type Table = std::collections::HashMap<u64, Declared, BuildHasherDefault<rustc_hash::FxHasher>>;

/// The current table. A reader may still hold an earlier one, so a table that
/// was replaced stays allocated; there is one replacement per type.
static TABLE: AtomicPtr<Table> = AtomicPtr::new(std::ptr::null_mut());
static WRITER: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn table() -> Option<&'static Table> {
    // SAFETY: a published table is never freed or written again.
    unsafe { TABLE.load(Atomic::Acquire).as_ref() }
}

/// The functions the type numbered `id` writes.
pub(crate) fn declared(id: u64) -> Option<Declared> {
    table()?.get(&id).copied()
}

/// Records the functions of the type numbered `id`: the address of each, zero
/// for one the type leaves out, and whether they take their values by address.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_declare_order(id: i64, cmp_addr: i64, eq_addr: i64, by_address: i64) {
    let function = |address: i64| UserCmp::new(address.max(0) as usize, by_address);
    let entry = Declared {
        cmp: function(cmp_addr),
        eq: function(eq_addr),
    };
    let id = id as u64;
    if declared(id) == Some(entry) {
        return;
    }
    let _writing = WRITER.lock();
    let mut next = table().cloned().unwrap_or_default();
    next.insert(id, entry);
    TABLE.store(Box::into_raw(Box::new(next)), Atomic::Release);
}

impl UserCmp {
    /// Orders the values at `a` and `b`.
    ///
    /// # Safety
    /// Each address holds a value of the type the function was compiled for,
    /// or the one word that names it where the function takes a word.
    pub(crate) unsafe fn order_at(self, a: *const u8, b: *const u8) -> Ordering {
        if self.takes_address() {
            // SAFETY: both addresses hold values of the function's type (contract).
            return unsafe { self.order_addresses(a, b) };
        }
        // SAFETY: both addresses hold one readable word (contract).
        let (a, b) = unsafe {
            (
                a.cast::<i64>().read_unaligned(),
                b.cast::<i64>().read_unaligned(),
            )
        };
        // SAFETY: the function takes its values by word (checked above).
        unsafe { self.order_word(a, b) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C-unwind" fn descending(a: i64, b: i64) -> i64 {
        b - a
    }

    #[test]
    fn a_recorded_function_orders_the_values_of_its_type() {
        let address = descending as *const () as usize as i64;
        gos_rt_declare_order(7_001, address, 0, 0);
        let found = declared(7_001).expect("recorded above");
        assert!(found.eq.is_none());
        let (a, b) = (1i64, 2i64);
        let cmp = found.cmp.expect("recorded above");
        // SAFETY: both addresses hold one word, which the function takes.
        let order = unsafe { cmp.order_at((&raw const a).cast(), (&raw const b).cast()) };
        assert_eq!(order, Ordering::Greater);
        assert!(declared(7_002).is_none());
    }
}
