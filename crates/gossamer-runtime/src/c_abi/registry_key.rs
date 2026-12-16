//! Handles that own an entry of a runtime registry.
//!
//! An open file or socket lives in a registry keyed by id, which every call
//! on it looks up. The handle a program holds is a counted node owning that
//! id, so the entry - and the descriptor it holds - is removed when the last
//! copy of the handle is gone, as well as by an explicit `close`.

/// One registry entry, removed with the last share of the handle naming it.
pub struct RegistryKey {
    id: i64,
    retire: fn(i64),
}

super::rc::managed_handle!(RegistryKey);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        (self.retire)(self.id);
    }
}

/// A handle owning registry entry `id`, which `retire` removes when the
/// handle's last share is released. Answers `0`, having retired the entry,
/// when the handle cannot be allocated.
#[must_use]
pub fn key_handle(id: i64, retire: fn(i64)) -> i64 {
    let node = super::rc::alloc_managed(RegistryKey { id, retire });
    if node.is_null() {
        retire(id);
        return 0;
    }
    node.expose_provenance() as i64
}

/// The registry id the handle `h` owns; `0`, which names no entry, for a
/// null handle.
#[must_use]
pub fn key_id(h: i64) -> i64 {
    if h == 0 {
        return 0;
    }
    let node = std::ptr::with_exposed_provenance::<RegistryKey>(h as usize);
    // SAFETY: a non-null handle from compiled code is a `RegistryKey` node the
    // caller holds a share of, live for this read.
    unsafe { (*node).id }
}

/// How many locks a [`Shards`] registry is split across.
const SHARDS: usize = 64;

/// A registry of runtime objects by id, split across shards that each have
/// a lock of their own, so calls on different objects neither wait on one
/// another nor share a contended cache line.
pub struct Shards<T> {
    shards: [parking_lot::Mutex<Option<std::collections::HashMap<i64, T>>>; SHARDS],
}

impl<T: Clone> Shards<T> {
    /// An empty registry.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            shards: [const { parking_lot::Mutex::new(None) }; SHARDS],
        }
    }

    fn shard(&self, id: i64) -> &parking_lot::Mutex<Option<std::collections::HashMap<i64, T>>> {
        // `rem_euclid` by a positive divisor answers `0..SHARDS`.
        &self.shards[id.rem_euclid(SHARDS as i64) as usize]
    }

    /// The object registered under `id`.
    pub fn get(&self, id: i64) -> Option<T> {
        self.shard(id).lock().as_ref()?.get(&id).cloned()
    }

    /// Registers `value` under `id`.
    pub fn insert(&self, id: i64, value: T) {
        self.shard(id)
            .lock()
            .get_or_insert_with(std::collections::HashMap::new)
            .insert(id, value);
    }

    /// Removes and answers the object registered under `id`.
    pub fn remove(&self, id: i64) -> Option<T> {
        self.shard(id).lock().as_mut()?.remove(&id)
    }
}

impl<T: Clone> Default for Shards<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;

    static RETIRED: AtomicI64 = AtomicI64::new(0);

    fn retire(id: i64) {
        RETIRED.store(id, Ordering::SeqCst);
    }

    #[test]
    fn the_entry_is_retired_with_the_last_share() {
        let h = key_handle(41, retire);
        assert_eq!(key_id(h), 41);
        let node = std::ptr::with_exposed_provenance_mut::<u8>(h as usize);
        // SAFETY: `node` is the live handle made above.
        unsafe { crate::c_abi::rc::gos_rt_rc_retain(node) };
        // SAFETY: each release gives back a share taken above.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(node) };
        assert_eq!(RETIRED.load(Ordering::SeqCst), 0, "a share is still held");
        // SAFETY: the last share, taken by `key_handle`.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(node) };
        assert_eq!(RETIRED.load(Ordering::SeqCst), 41);
    }
}
