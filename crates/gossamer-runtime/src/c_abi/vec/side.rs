//! Side records of vector headers: the per-vector data most vectors never
//! need, kept out of the 32-byte header and found by the header's address.
//!
//! A header carries [`super::VEC_SIDE_FLAG`] exactly while it has a record,
//! so a vector without one never touches the table. Every path that frees a
//! flagged header removes its record first, so an address the allocator hands
//! out again never finds a record of the header that held it before.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

use rustc_hash::FxHashMap;

use super::VecOwner;

/// What a header's side record holds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Side {
    /// The guarded-aggregate element meta of an `AGGR_GUARDED` vector, a
    /// static table the compiler emits; null when unset.
    pub(crate) elem_meta: *const i64,
    /// The vector's owner record (aggregate-owned layout, iterator identity
    /// and mutation count); null when unset.
    pub(crate) owner: *mut VecOwner,
    /// Whether this header frees `owner` when it goes. A window shares its
    /// parent's record and frees none.
    pub(crate) owns_owner: bool,
}

// SAFETY: the pointers name a static table and a boxed owner record that
// lives as long as the header holding it; the table only stores them.
unsafe impl Send for Side {}

impl Side {
    const EMPTY: Self = Self {
        elem_meta: std::ptr::null(),
        owner: std::ptr::null_mut(),
        owns_owner: false,
    };
}

/// One shard of the table. Header addresses are keys no input chooses, so
/// they take the fast hash.
type Shard = parking_lot::Mutex<Option<FxHashMap<usize, Side>>>;

/// Shards, so vectors on different threads rarely wait on one lock.
const SHARDS: usize = 64;

static TABLE: [Shard; SHARDS] = [const { parking_lot::Mutex::new(None) }; SHARDS];

fn shard_index(header: usize) -> usize {
    // Headers are at least 32 bytes apart, so the bits above that spread
    // them.
    (header >> 5) % SHARDS
}

fn shard(header: usize) -> &'static Shard {
    &TABLE[shard_index(header)]
}

/// A shard's change count, alone on its cache line so that threads changing
/// records in one shard leave the counts other shards' readers check alone.
#[repr(align(64))]
struct Epoch(AtomicU64);

/// Advanced after every change to a shard. A thread's cached record is current
/// only while its shard's count is the one it read before reading the shard.
static EPOCHS: [Epoch; SHARDS] = [const { Epoch(AtomicU64::new(1)) }; SHARDS];

fn epoch(header: usize) -> &'static AtomicU64 {
    &EPOCHS[shard_index(header)].0
}

/// Cached records per thread, by header address. An element access of a vector
/// with a record reads it on every call, so the hot path skips the lock.
const CACHED: usize = 8;

/// One cached record: header address, the epoch it was read at, and the record
/// (`None` for a header that had none).
type Cached = (usize, u64, Option<Side>);

thread_local! {
    static CACHE: [Cell<Cached>; CACHED] = const { [const { Cell::new((0, 0, None)) }; CACHED] };
}

fn cache_slot(header: usize) -> usize {
    (header >> 5) % CACHED
}

/// The record of the header at `header`, if it has one.
#[inline]
pub(crate) fn get(header: usize) -> Option<Side> {
    let epoch = epoch(header).load(Ordering::Acquire);
    let slot = cache_slot(header);
    if let Ok(Some(record)) = CACHE.try_with(|cache| {
        let (at, read_at, record) = cache[slot].get();
        (at == header && read_at == epoch).then_some(record)
    }) {
        return record;
    }
    read_through(header, epoch, slot)
}

/// [`get`] from the table, cached for this thread as read at `epoch`.
#[cold]
#[inline(never)]
fn read_through(header: usize, epoch: u64, slot: usize) -> Option<Side> {
    let record = shard(header)
        .lock()
        .as_ref()
        .and_then(|records| records.get(&header).copied());
    let _ = CACHE.try_with(|cache| cache[slot].set((header, epoch, record)));
    record
}

/// Changes (or creates) the record of the header at `header`.
pub(crate) fn update(header: usize, f: impl FnOnce(&mut Side)) {
    {
        let mut shard = shard(header).lock();
        f(shard
            .get_or_insert_with(FxHashMap::default)
            .entry(header)
            .or_insert(Side::EMPTY));
    }
    epoch(header).fetch_add(1, Ordering::Release);
}

/// Removes and answers the record of the header at `header`.
pub(crate) fn remove(header: usize) -> Option<Side> {
    let record = shard(header)
        .lock()
        .as_mut()
        .and_then(|records| records.remove(&header));
    epoch(header).fetch_add(1, Ordering::Release);
    record
}

#[cfg(test)]
mod tests {
    use super::{CACHED, get, remove, update};

    /// A block whose address keys no other test's records, with room for
    /// `count` header-sized keys 32 bytes apart.
    fn headers(count: usize) -> (Vec<[u8; 32]>, Vec<usize>) {
        let block = vec![[0u8; 32]; count];
        let keys = block
            .iter()
            .map(|h| std::ptr::from_ref(h) as usize)
            .collect();
        (block, keys)
    }

    fn meta_of(at: usize) -> Option<*const i64> {
        get(at).map(|record| record.elem_meta)
    }

    #[test]
    fn a_record_reads_back_until_it_is_removed() {
        let (_block, keys) = headers(1);
        let at = keys[0];
        let meta = 7i64;
        assert!(get(at).is_none());
        update(at, |record| record.elem_meta = &raw const meta);
        assert_eq!(meta_of(at), Some(&raw const meta));
        assert!(remove(at).is_some());
        assert!(get(at).is_none());
        assert!(remove(at).is_none());
    }

    #[test]
    fn a_change_shows_through_a_cached_read() {
        let (_block, keys) = headers(1);
        let at = keys[0];
        let (first, second) = (1i64, 2i64);
        update(at, |record| record.elem_meta = &raw const first);
        assert_eq!(meta_of(at), Some(&raw const first));
        update(at, |record| record.elem_meta = &raw const second);
        assert_eq!(meta_of(at), Some(&raw const second));
        remove(at);
    }

    #[test]
    fn a_header_freed_and_its_address_reused_finds_no_record() {
        let meta = 3i64;
        let (block, keys) = headers(1);
        update(keys[0], |record| record.elem_meta = &raw const meta);
        assert!(get(keys[0]).is_some());
        remove(keys[0]);
        drop(block);
        // The allocator may hand the same address out again; the record went
        // with the header that held it.
        let (_again, keys) = headers(1);
        assert!(get(keys[0]).is_none());
    }

    #[test]
    fn a_change_made_on_another_thread_shows_here() {
        let (_block, keys) = headers(1);
        let at = keys[0];
        static FIRST: i64 = 1;
        static SECOND: i64 = 2;
        update(at, |record| record.elem_meta = &raw const FIRST);
        assert_eq!(meta_of(at), Some(&raw const FIRST));
        std::thread::spawn(move || update(at, |record| record.elem_meta = &raw const SECOND))
            .join()
            .expect("the updating thread finishes");
        assert_eq!(meta_of(at), Some(&raw const SECOND));
        std::thread::spawn(move || {
            remove(at);
        })
        .join()
        .expect("the removing thread finishes");
        assert!(get(at).is_none());
    }

    #[test]
    fn headers_sharing_a_cache_slot_keep_their_own_records() {
        // Keys `CACHED` headers apart fall in the same per-thread cache slot.
        let (_block, keys) = headers(CACHED + 1);
        let (a, b) = (keys[0], keys[CACHED]);
        let (first, second) = (1i64, 2i64);
        update(a, |record| record.elem_meta = &raw const first);
        update(b, |record| record.elem_meta = &raw const second);
        for _ in 0..3 {
            assert_eq!(meta_of(a), Some(&raw const first));
            assert_eq!(meta_of(b), Some(&raw const second));
        }
        remove(a);
        assert!(get(a).is_none());
        assert_eq!(meta_of(b), Some(&raw const second));
        remove(b);
    }
}
