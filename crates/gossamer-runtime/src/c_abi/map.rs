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

use gossamer_abi::TUPLE_TAG_NESTED;

use super::*;

// ---------------------------------------------------------------
// HashMap runtime - typed-storage variants over rustc-hash's
// FxHashMap. Auto-promotes Empty → I64I64 / StrI64 / StrStr /
// Bytes on first typed call. The i64-keyed/i64-valued shape
// (counter / scoreboard hot paths) avoids per-op `Vec<u8>`
// allocation and uses FxHash directly on the
// 8-byte key.
// ---------------------------------------------------------------

use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicUsize, Ordering};

use super::map_table::{Table, TableOrder};
use super::slot_key::UserCmp;

/// A mutex whose lock is *biased* to the goroutine that owns the map:
/// while the map has not escaped to another goroutine it is accessed
/// with no locking at all, and only an escaped (shared) map pays the
/// `parking_lot` acquire/release on each operation.
///
/// Gossamer's model is "share by communicating": an ordinary
/// `HashMap` lives on one goroutine and is never touched concurrently,
/// so the per-operation lock the unconditional mutex imposed was pure
/// overhead on the common path (the k-mer-counter hot loop pays it tens
/// of millions of times). A map only becomes reachable from a second
/// goroutine through an explicit escape point - captured by a `go` /
/// `spawn` closure, or sent on a channel - and the codegen marks it
/// `shared` *on the owning goroutine, before the value is published*
/// (the same protocol `RcHeader` / string values use via
/// `gos_rt_rc_mark_shared`). After that flip every operation locks, so
/// concurrent access to a genuinely shared map is fully synchronized -
/// strictly safer than Go's unsynchronized maps, with zero cost when no
/// sharing exists.
struct BiasedLock<T> {
    shared: AtomicBool,
    // Lookups on a shared map hold it shared, so goroutines read at once;
    // anything that changes the table or the map holds it alone.
    inner: parking_lot::RwLock<T>,
    /// The table of a pinned map ([`map_pin`]). Any thread may read it without a
    /// lock, because it is never written or freed. Null for other maps, and after
    /// the first write to a pinned map, which gives the map a new table.
    pinned: AtomicPtr<MapStorage>,
    /// The table of a frozen map ([`map_freeze`]), whose reference the map holds
    /// for its readers until the map itself is freed. Null for other maps.
    frozen: AtomicPtr<MapStorage>,
    /// The owner class of the frozen table's values.
    frozen_owner: AtomicU8,
    /// The goroutine-local word of the goroutine updating the map through
    /// its `MutexCell` ([`journal::begin`]), 0 when none is. The cell's gate
    /// keeps every other goroutine out while it is set.
    journaled_by: AtomicUsize,
    /// Set for the map a `MutexCell` guards. Every access to it holds the
    /// cell's gate, and the cell hands out copies rather than this map, so
    /// its readers share the gate's exclusion and take no lock of the map's.
    cell_guarded: AtomicBool,
}

impl<T> BiasedLock<T> {
    fn new(value: T) -> Self {
        BiasedLock {
            shared: AtomicBool::new(false),
            inner: parking_lot::RwLock::new(value),
            pinned: AtomicPtr::new(std::ptr::null_mut()),
            frozen: AtomicPtr::new(std::ptr::null_mut()),
            frozen_owner: AtomicU8::new(0),
            journaled_by: AtomicUsize::new(0),
            cell_guarded: AtomicBool::new(false),
        }
    }

    /// Acquires access to the protected value. Lock-free for a
    /// goroutine-local map; takes the real lock once the map is shared.
    #[inline]
    fn lock_raw(&self) -> BiasedGuard<'_, T> {
        if self.shared.load(Ordering::Acquire) && !self.updated_here() {
            BiasedGuard::Locked(self.inner.write())
        } else {
            // The map is owned by a single goroutine, so no other thread
            // can touch `inner` for the duration of this borrow. The flip
            // to `shared` happens on this goroutine before the map is
            // published to any other (see the type doc), so the load
            // above cannot miss an escape that another thread could race.
            // SAFETY: a local (unshared) map is touched only by the goroutine that owns it, so no
            // other borrow of `inner` exists while this guard lives.
            BiasedGuard::Local(unsafe { &mut *self.inner.data_ptr() })
        }
    }

    /// Whether the running goroutine holds this map's `MutexCell` alone for an
    /// update. The cell's gate then keeps every other goroutine out, so the
    /// map's own lock is not taken.
    #[inline]
    fn updated_here(&self) -> bool {
        let by = self.journaled_by.load(Ordering::Relaxed) & !journal::HELD_WITHOUT_JOURNAL;
        by != 0 && by == gossamer_coro::local_word()
    }

    /// Marks the map shared so every subsequent operation synchronizes.
    /// Called on the owning goroutine before the map escapes; idempotent.
    #[inline]
    fn mark_shared(&self) {
        self.shared.store(true, Ordering::Release);
    }
}

/// Access handle from [`BiasedLock::lock`]. Derefs to the protected
/// value in both the lock-free and the locked case; the `Locked`
/// variant releases the mutex on drop.
enum BiasedGuard<'a, T> {
    Local(&'a mut T),
    Locked(parking_lot::RwLockWriteGuard<'a, T>),
}

impl<T> Deref for BiasedGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        match self {
            BiasedGuard::Local(r) => r,
            BiasedGuard::Locked(g) => g,
        }
    }
}

impl<T> DerefMut for BiasedGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        match self {
            BiasedGuard::Local(r) => r,
            BiasedGuard::Locked(g) => g,
        }
    }
}

/// A map's entries: held by this map alone, or shared with the copies made
/// of it until one of them writes. A copy of a map shares its table, so
/// copying costs the same whatever the map holds, and the first write to a
/// shared table gives the writer a table of its own.
struct MapTable {
    /// The entries while this map holds them alone; empty while `shared`.
    own: MapStorage,
    /// The table this map shares with its copies, and the owner class of its
    /// values.
    shared: Option<(Arc<MapStorage>, u8)>,
}

impl MapTable {
    fn own(storage: MapStorage) -> Self {
        Self {
            own: storage,
            shared: None,
        }
    }

    /// A share of this table for a copy of the map, turning the table into a
    /// shared one.
    fn share(&mut self, owner: u8) -> Self {
        if self.shared.is_none() {
            if matches!(self.own, MapStorage::Empty) {
                return Self::own(MapStorage::Empty);
            }
            let me = std::ptr::from_ref(self) as usize;
            let before = (journal::active() && journal::is_cell_table(me))
                .then(|| journal::table_address(&self.own))
                .flatten();
            let table = std::mem::replace(&mut self.own, MapStorage::Empty);
            let table = Arc::new(table);
            // A table an update journals now lives in the shared block, where
            // the copy's writes still reach it until one of them unshares it.
            if let Some(before) = before {
                journal::moved(before, journal::table_address(&table));
            }
            self.shared = Some((table, owner));
        }
        Self {
            own: MapStorage::Empty,
            shared: self.shared.clone(),
        }
    }

    /// Releases the values of the entries, when this map is the last holder
    /// of its table. `owner` is the owner class of an unshared table's values.
    ///
    /// # Safety
    ///
    /// The table is the one a map being freed held.
    unsafe fn release_entries(&mut self, owner: u8) {
        match self.shared.take() {
            Some((table, shared_owner)) => {
                if let Some(last) = Arc::into_inner(table) {
                    // SAFETY: this map held the last share of the table, whose values are of
                    // class `shared_owner`.
                    unsafe { release_storage_entries(shared_owner, &last) };
                }
            }
            // SAFETY: the table belongs to the map alone, its values of class `owner`.
            None => unsafe { release_storage_entries(owner, &self.own) },
        }
    }
}

impl Deref for MapTable {
    type Target = MapStorage;
    #[inline]
    fn deref(&self) -> &MapStorage {
        match &self.shared {
            Some((table, _)) => table,
            None => &self.own,
        }
    }
}

impl DerefMut for MapTable {
    #[inline]
    fn deref_mut(&mut self) -> &mut MapStorage {
        if let Some((table, owner)) = self.shared.take() {
            let me = std::ptr::from_ref(self) as usize;
            let before = (journal::active() && journal::is_cell_table(me))
                .then(|| journal::table_address(&table))
                .flatten();
            self.own = unshared_table(table, owner);
            // A table an update journals now lives here.
            if let Some(before) = before {
                journal::moved(before, journal::table_address(&self.own));
            }
        }
        &mut self.own
    }
}

impl BiasedLock<MapTable> {
    /// Acquires access to a map's entries (see [`BiasedLock::lock_raw`]).
    #[inline]
    fn lock(&self) -> MapGuard<'_> {
        MapGuard {
            table: self.lock_raw(),
            pinned: &self.pinned,
        }
    }

    /// Read access to the entries. Takes no lock if the map is pinned, and
    /// the lock shared with other readers if the map is shared.
    #[inline]
    fn read(&self) -> MapRead<'_> {
        // SAFETY: a pinned table is never freed or written ([`map_pin`]).
        if let Some(table) = unsafe { self.pinned.load(Ordering::Acquire).as_ref() } {
            return MapRead::Pinned(table);
        }
        if self.cell_guarded.load(Ordering::Acquire) {
            // SAFETY: the cell's gate is held by every accessor of a guarded
            // map, so no writer runs while this reader does (see the field).
            return MapRead::Guarded(unsafe { &*self.inner.data_ptr() });
        }
        if self.shared.load(Ordering::Acquire) && !self.updated_here() {
            // A reader on this goroutine may already hold it shared, so a
            // waiting writer must not hold this one off.
            return MapRead::Shared(self.inner.read_recursive());
        }
        MapRead::Locked(self.lock())
    }
}

/// Access to a map's entries for reading ([`BiasedLock::read`]).
enum MapRead<'a> {
    Pinned(&'a MapStorage),
    Guarded(&'a MapTable),
    Shared(parking_lot::RwLockReadGuard<'a, MapTable>),
    Locked(MapGuard<'a>),
}

impl Deref for MapRead<'_> {
    type Target = MapStorage;
    #[inline]
    fn deref(&self) -> &MapStorage {
        match self {
            MapRead::Pinned(table) => table,
            MapRead::Guarded(table) => table,
            MapRead::Shared(guard) => guard,
            MapRead::Locked(guard) => guard,
        }
    }
}

/// Access to a map's entries: reads see the table, shared or not, and a
/// write gives the map a table of its own first.
struct MapGuard<'a> {
    table: BiasedGuard<'a, MapTable>,
    pinned: &'a AtomicPtr<MapStorage>,
}

impl MapGuard<'_> {
    /// The table itself, shared or not.
    fn table(&mut self) -> &mut MapTable {
        &mut self.table
    }

    /// Makes readers use the lock again, because the map is about to change.
    fn unpin(&mut self) {
        if !self.pinned.load(Ordering::Relaxed).is_null() {
            self.pinned.store(std::ptr::null_mut(), Ordering::Release);
        }
    }
}

impl Deref for MapGuard<'_> {
    type Target = MapStorage;
    #[inline]
    fn deref(&self) -> &MapStorage {
        &self.table
    }
}

impl DerefMut for MapGuard<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut MapStorage {
        self.unpin();
        &mut self.table
    }
}

/// Gives `map` a table of its own, for an entry point that answers a value
/// the caller writes where the table holds it.
fn own_table(map: &GosMap) {
    let mut guard = map.storage.lock();
    let _: &mut MapStorage = &mut guard;
}

/// The entries of a shared table for a holder about to write: the table
/// itself when no other holder is left, a copy of it otherwise.
#[cold]
fn unshared_table(mut table: Arc<MapStorage>, owner: u8) -> MapStorage {
    if let Some(alone) = Arc::get_mut(&mut table) {
        return std::mem::replace(alone, MapStorage::Empty);
    }
    let copy = clone_map_storage(&table, owner);
    crate::c_abi::ledger::map_table_copy();
    // The other holders may have let go while the copy was made.
    if let Some(last) = Arc::into_inner(table) {
        // SAFETY: this holder held the last share of the table, whose values are of class
        // `owner`.
        unsafe { release_storage_entries(owner, &last) };
    }
    copy
}

/// Layout-sensitive: the first 8 bytes hold the current element
/// count so the generic `gos_rt_arr_len` returns the right value
/// without needing a HashMap-specific dispatch.
#[repr(C)]
pub struct GosMap {
    /// The entry count, written under the storage lock and read without it.
    len_cache: MapLen,
    storage: BiasedLock<MapTable>,
    /// Ownership destructor for pointer-valued entries. The map keeps exactly
    /// one share per entry, releases overwritten/removed/remaining entries,
    /// and retains before handing an optional value to the caller. It is set
    /// immediately after construction from the checked map value type.
    value_owner: AtomicU8,
    /// Whether the keys are float bit patterns, which order by value.
    float_keys: std::sync::atomic::AtomicBool,
    /// [`MAP_HASHED`] for a `Map`; for a `BTreeMap`, the order its word keys
    /// take ([`MAP_ORDERED_SIGNED`] or [`MAP_ORDERED_UNSIGNED`]).
    ordered: AtomicU8,
    /// Address of the key type's own `cmp` for a `BTreeMap` whose key writes
    /// one, and zero for a key the language orders. A key ordered this way is
    /// stored as the slots that comparator reads.
    user_cmp: std::sync::atomic::AtomicUsize,
    /// Whether that comparator takes its keys by address (an aggregate) or by
    /// value (a one-word key).
    user_cmp_form: std::sync::atomic::AtomicU8,
    /// Whether the keys hold a value of a type with `impl Drop`. Such a key
    /// cannot be rebuilt from its content, so the map stores the key's own
    /// slots, keeps a reference to each counted word, and orders the slots by
    /// their content.
    held_keys: std::sync::atomic::AtomicBool,
    /// Owners beyond the first: a closure environment sharing the map with
    /// the frame that built it. The table is freed when the last one lets go.
    extra_holders: AtomicU32,
}

/// A map's entry count. Every write happens under the map's storage lock, so
/// a plain load and store suffice; readers that take no lock see either count.
#[derive(Debug)]
struct MapLen(std::sync::atomic::AtomicI64);

impl MapLen {
    const fn new(len: i64) -> Self {
        Self(std::sync::atomic::AtomicI64::new(len))
    }

    fn get(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }

    fn set(&self, len: i64) {
        self.0.store(len, Ordering::Relaxed);
    }

    fn add(&self, by: i64) {
        self.set(self.get() + by);
    }
}

const MAP_HASHED: u8 = 0;
const MAP_ORDERED_SIGNED: u8 = 1;
const MAP_ORDERED_UNSIGNED: u8 = 2;

impl GosMap {
    /// The key type's own comparator, for a map ordered by one.
    fn user_cmp(&self) -> Option<UserCmp> {
        UserCmp::new(
            self.user_cmp.load(Ordering::Acquire),
            i64::from(self.user_cmp_form.load(Ordering::Acquire)),
        )
    }

    /// Whether this map's aggregate keys are stored as the slots a user
    /// comparator reads rather than as their content encoding.
    fn keys_are_slots(&self) -> bool {
        self.user_cmp().is_some() || self.held_keys.load(Ordering::Acquire)
    }

    /// The order a table keyed by stored words takes, or `None` for a hashed
    /// map.
    fn word_order(&self) -> Option<TableOrder> {
        if let Some(cmp) = self.user_cmp() {
            return Some(TableOrder::User(cmp));
        }
        let order = match self.ordered.load(Ordering::Acquire) {
            MAP_ORDERED_SIGNED => KeyOrder::Signed,
            MAP_ORDERED_UNSIGNED => KeyOrder::Unsigned,
            _ => return None,
        };
        Some(TableOrder::Word(order.for_map(self)))
    }

    /// The order a table keyed by bytes takes, or `None` for a hashed map.
    fn byte_order(&self) -> Option<TableOrder> {
        if let Some(cmp) = self.user_cmp() {
            return Some(TableOrder::User(cmp));
        }
        (self.ordered.load(Ordering::Acquire) != MAP_HASHED).then_some(TableOrder::Bytes)
    }

    /// The order a table keyed by aggregates encoded under `desc` takes, or
    /// `None` for a hashed map.
    fn skey_order(&self, desc: &[u8]) -> Option<TableOrder> {
        if let Some(cmp) = self.user_cmp() {
            return Some(TableOrder::User(cmp));
        }
        if desc_holds_nodes(desc) {
            return Some(TableOrder::Held(desc.into()));
        }
        (self.ordered.load(Ordering::Acquire) != MAP_HASHED).then(|| TableOrder::Skey(desc.into()))
    }
}

const MAP_VALUE_NONE: u8 = 0;
const MAP_VALUE_RC: u8 = 1;
const MAP_VALUE_VEC: u8 = 2;
const MAP_VALUE_MAP: u8 = 3;
const MAP_VALUE_SET: u8 = 4;
const MAP_VALUE_DEQUE: u8 = 5;
const MAP_VALUE_HEAP: u8 = 6;
const MAP_VALUE_WEAK: u8 = 7;
/// `String` values in word storage: the insert hands the map the caller's
/// share, which the map keeps, lends on a read, and releases when the entry
/// goes.
const MAP_VALUE_STR: u8 = 8;
/// `json::Value` values: an insert gives the map a handle, which the map frees
/// when the entry goes.
const MAP_VALUE_JSON: u8 = 9;

/// Whether a value stored under `owner` is a store with no reference count
/// (a `Map`, a `Set`, or a deque), so each holder of it needs a copy of its
/// own.
fn owner_copies_on_share(owner: u8) -> bool {
    matches!(owner, MAP_VALUE_MAP | MAP_VALUE_SET | MAP_VALUE_DEQUE)
}

/// Whether an insert's argument already carries the map's reference, so the
/// insert adds none: a `String` or a `json::Value` arrives as a consuming
/// argument.
fn owner_takes_moved_values(owner: u8) -> bool {
    matches!(owner, MAP_VALUE_STR | MAP_VALUE_JSON)
}

/// A map key of raw bytes.
///
/// Equality is [`bytes_eq`] rather than the standard slice comparison: a hash
/// table confirms the key on every probe that hits, and under the static-musl
/// release link the standard comparison is a libc byte loop. Hashing is the
/// slice's own, so a key hashes identically however it was built.
#[derive(Clone, Debug)]
pub(crate) struct ByteKey(Box<[u8]>);

impl ByteKey {
    /// The key's bytes.
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl From<Box<[u8]>> for ByteKey {
    #[inline]
    fn from(bytes: Box<[u8]>) -> Self {
        Self(bytes)
    }
}

impl From<Vec<u8>> for ByteKey {
    #[inline]
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes.into_boxed_slice())
    }
}

impl From<&[u8]> for ByteKey {
    #[inline]
    fn from(bytes: &[u8]) -> Self {
        Self(bytes.into())
    }
}

impl PartialEq for ByteKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        crate::c_abi::string::bytes_eq(&self.0, &other.0)
    }
}

impl Eq for ByteKey {}

impl PartialOrd for ByteKey {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ByteKey {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl std::hash::Hash for ByteKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&*self.0, state);
    }
}

/// The borrowed form of [`ByteKey`], so a lookup by slice hashes and compares
/// exactly as the owned key it is matched against.
#[repr(transparent)]
pub(crate) struct ByteKeyRef([u8]);

impl ByteKeyRef {
    /// The key's bytes.
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// Views `bytes` as a lookup key.
    #[inline]
    pub(crate) fn new(bytes: &[u8]) -> &Self {
        // SAFETY: `repr(transparent)` over `[u8]`, so the two have identical
        // layout and metadata and the reference is valid for the same region.
        unsafe { &*(std::ptr::from_ref::<[u8]>(bytes) as *const ByteKeyRef) }
    }
}

impl PartialEq for ByteKeyRef {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        crate::c_abi::string::bytes_eq(&self.0, &other.0)
    }
}

impl Eq for ByteKeyRef {}

impl std::hash::Hash for ByteKeyRef {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0, state);
    }
}

impl std::borrow::Borrow<ByteKeyRef> for ByteKey {
    #[inline]
    fn borrow(&self) -> &ByteKeyRef {
        ByteKeyRef::new(&self.0)
    }
}

enum MapStorage {
    Empty,
    I64I64(Table<i64, i64>),
    /// String-keyed maps store keys as `Box<[u8]>` (16 B header)
    /// rather than `Vec<u8>` (24 B header) - for the k-mer-counter
    /// hot shape (HashMap<String, i64> with millions of short
    /// keys), the saved 8 B per entry compounds visibly: ~8 MB
    /// off a 1 M-entry table. Same applies to `StrStr` keys and
    /// the `Bytes` byte-erased fallback.
    StrI64(Table<ByteKey, i64>),
    StrStr(Table<ByteKey, Box<[u8]>>),
    I64Str(Table<i64, Box<[u8]>>),
    Bytes(Table<ByteKey, Box<[u8]>>),
    /// Struct / aggregate keys: the key is the flat content bytes of the
    /// aggregate (so two distinct allocations of an equal value hash and
    /// compare equal, matching the VM), the value is an 8-byte word - an
    /// `i64`, or a heap pointer for `String` / struct values.
    ///
    /// `desc` is the slot descriptor the keys were encoded with (one byte per
    /// slot, `s` for a scalar word and `S` for a string). Keeping it beside
    /// the entries is what lets a snapshot turn the stored bytes back into
    /// the aggregate the program wrote.
    SkeyVal {
        entries: Table<ByteKey, i64>,
        desc: Box<[u8]>,
    },
    /// Enum keys: the key is the canonical encoding of the enum node's
    /// discriminant and payload (so two equal-valued nodes at distinct
    /// allocations share a slot, matching the VM). An enum's layout varies
    /// per variant, so instead of rebuilding a key from its bytes the entry
    /// keeps the representative node the map retained, which a snapshot hands
    /// back as the value the program wrote.
    EkeyVal {
        entries: Table<ByteKey, EnumEntry>,
    },
}

impl MapStorage {
    /// Removes every entry, keeping the kind of table, and so its place. The
    /// caller has given back what the entries held.
    fn empty_keeping_kind(&mut self) {
        match self {
            Self::I64I64(t) => *t = t.empty_like(),
            Self::StrI64(t) => *t = t.empty_like(),
            Self::StrStr(t) | Self::Bytes(t) => *t = t.empty_like(),
            Self::I64Str(t) => *t = t.empty_like(),
            Self::SkeyVal { entries, .. } => *entries = entries.empty_like(),
            Self::EkeyVal { entries } => *entries = entries.empty_like(),
            Self::Empty => {}
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::I64I64(t) => t.len(),
            Self::StrI64(t) | Self::SkeyVal { entries: t, .. } => t.len(),
            Self::StrStr(t) | Self::Bytes(t) => t.len(),
            Self::I64Str(t) => t.len(),
            Self::EkeyVal { entries } => entries.len(),
        }
    }

    /// Number of entries whose word key orders before `key` (at or before it
    /// when `inclusive`).
    fn rank_word(&self, key: i64, inclusive: bool) -> usize {
        match self {
            Self::I64I64(t) => t.rank(&key, inclusive),
            Self::I64Str(t) => t.rank(&key, inclusive),
            _ => 0,
        }
    }

    /// Number of entries whose byte key orders before `key` (at or before it
    /// when `inclusive`).
    fn rank_bytes(&self, key: &[u8], inclusive: bool) -> usize {
        let key = ByteKeyRef::new(key);
        match self {
            Self::StrI64(t) | Self::SkeyVal { entries: t, .. } => t.rank(key, inclusive),
            Self::StrStr(t) | Self::Bytes(t) => t.rank(key, inclusive),
            Self::EkeyVal { entries } => entries.rank(key, inclusive),
            _ => 0,
        }
    }

    /// The entries ranked `lo..hi` as storage of the same shape: moved out of
    /// this one when `take`, copied otherwise, each copied value taking its
    /// own share under `owner`.
    fn window(&mut self, lo: usize, hi: usize, take: bool, owner: u8) -> Self {
        // SAFETY: every word the window copies is a value the map owns, of the owner class
        // `owner` names.
        let word = |v: &i64| unsafe { share_owned_value_tag(owner, *v) };
        match self {
            Self::Empty => Self::Empty,
            Self::I64I64(t) => Self::I64I64(t.window(lo, hi, take, word)),
            Self::StrI64(t) => Self::StrI64(t.window(lo, hi, take, word)),
            Self::SkeyVal { entries, desc } => {
                let window = entries.window(lo, hi, take, word);
                if !take && window.keys_own_slots() {
                    for key in window.keys() {
                        // A copied entry names the words the source's key
                        // does, so it takes a share of each; a taken one
                        // carries the share the source held.
                        // SAFETY: the slots hold the words `desc` names.
                        unsafe {
                            crate::c_abi::slot_key::retain_slots(key.as_slice(), Some(desc), false);
                        }
                    }
                }
                Self::SkeyVal {
                    entries: window,
                    desc: desc.clone(),
                }
            }
            Self::StrStr(t) => Self::StrStr(t.window(lo, hi, take, Clone::clone)),
            Self::I64Str(t) => Self::I64Str(t.window(lo, hi, take, Clone::clone)),
            Self::Bytes(t) => Self::Bytes(t.window(lo, hi, take, Clone::clone)),
            Self::EkeyVal { entries } => Self::EkeyVal {
                entries: entries.window(lo, hi, take, |e| {
                    if !e.key_node.is_null() {
                        // SAFETY: `key_node` is a live node the entry owns a share of (non-null,
                        // checked above).
                        unsafe { crate::c_abi::rc::gos_rt_rc_retain(e.key_node) };
                    }
                    EnumEntry {
                        value: e.value,
                        key_node: e.key_node,
                    }
                }),
            },
        }
    }

    /// Rebuilds an empty table in the kind `map` now asks for, keeping the
    /// storage shape a typed constructor chose.
    fn reorder(&mut self, map: &GosMap) {
        match self {
            Self::Empty => {}
            Self::I64I64(t) => *t = Table::for_order(map.word_order()),
            Self::I64Str(t) => *t = Table::for_order(map.word_order()),
            Self::StrI64(t) => *t = Table::for_order(map.byte_order()),
            Self::StrStr(t) | Self::Bytes(t) => *t = Table::for_order(map.byte_order()),
            Self::SkeyVal { entries, desc } => *entries = Table::for_order(map.skey_order(desc)),
            Self::EkeyVal { entries } => *entries = Table::for_order(map.byte_order()),
        }
    }
}

/// One entry of an enum-keyed map: the stored value word and the retained
/// key node the map hands back from `keys()` / `iter()`.
pub(crate) struct EnumEntry {
    value: i64,
    key_node: *mut u8,
}

// SAFETY: `key_node` is an RC-managed node the map owns a share of for as
// long as the entry lives; the map's own lock serialises every access to it,
// exactly as it does for the string and blob pointers the other storage
// variants hold.
unsafe impl Send for EnumEntry {}
// SAFETY: as for `Send`: the map's lock serialises every access to `key_node`.
unsafe impl Sync for EnumEntry {}

/// One entry of a map, in the shape a comparison reads it: the key and value
/// each as the word they are stored as, or as their bytes.
#[derive(PartialEq, Eq, Hash)]
enum EntryPart {
    Word(i64),
    Bytes(Box<[u8]>),
}

/// How a map's value word is read when it is a bare word rather than stored
/// bytes. The compiled tiers pass the kind the value's declared type names,
/// because the storage keeps no type of its own.
mod map_value_kind {
    /// An `f64`, compared as the float it spells rather than as its bits.
    pub(super) const FLOAT: i64 = 1;
    /// A runtime `String`, compared by the bytes it holds.
    pub(super) const STRING: i64 = 2;
    /// A single-slot field the descriptor describes - a sequence, a string -
    /// canonicalised from the slot the value word occupies.
    pub(super) const DESC_SLOT: i64 = 3;
    /// A block of slots the descriptor describes, addressed by the value word.
    pub(super) const DESC_BLOCK: i64 = 4;
}

/// Reads a value word as the part a comparison uses, per the declared kind.
/// A value the runtime keeps as one word may still stand for a whole value -
/// a string, a sequence, an aggregate - so `desc` names the shape to fold it
/// into content bytes by, the same encoding a content key is built with.
unsafe fn value_part(word: i64, kind: i64, desc: *const c_char) -> EntryPart {
    if kind == map_value_kind::STRING {
        if word == 0 {
            return EntryPart::Bytes(Box::default());
        }
        // SAFETY: a non-zero `String` value word is a live string body the map owns.
        let text = unsafe { crate::c_abi::gos_str_arg_bytes(word as *const std::ffi::c_char) };
        return EntryPart::Bytes(text.to_vec().into_boxed_slice());
    }
    if matches!(kind, map_value_kind::DESC_SLOT | map_value_kind::DESC_BLOCK) && !desc.is_null() {
        let block: *const u8 = if kind == map_value_kind::DESC_SLOT {
            std::ptr::from_ref(&word).cast()
        } else {
            std::ptr::with_exposed_provenance(word as usize)
        };
        if block.is_null() {
            return EntryPart::Bytes(Box::default());
        }
        // SAFETY: `block` is non-null (checked above) and addresses the value's slots, laid out
        // as `desc` describes.
        if let Some(bytes) = unsafe { build_skey_for_set(block, desc) } {
            return EntryPart::Bytes(bytes.into_boxed_slice());
        }
    }
    EntryPart::Word(word)
}

/// Snapshots a map's entries in a shape that is the same for every storage
/// the same static type can settle into.
unsafe fn map_entry_parts(
    m: &GosMap,
    value_kind: i64,
    value_desc: *const c_char,
) -> Vec<(EntryPart, EntryPart)> {
    let storage = m.storage.read();
    let bytes = |b: &[u8]| EntryPart::Bytes(b.to_vec().into_boxed_slice());
    match &*storage {
        MapStorage::Empty => Vec::new(),
        MapStorage::I64I64(inner) => inner
            .iter()
            .map(|(k, v)| {
                // SAFETY: every value word is one the map owns, of the kind `value_kind` names.
                (EntryPart::Word(*k), unsafe {
                    value_part(*v, value_kind, value_desc)
                })
            })
            .collect(),
        MapStorage::StrI64(inner) => inner
            .iter()
            .map(|(k, v)| {
                // SAFETY: every value word is one the map owns, of the kind `value_kind` names.
                (bytes(k.as_slice()), unsafe {
                    value_part(*v, value_kind, value_desc)
                })
            })
            .collect(),
        MapStorage::StrStr(inner) | MapStorage::Bytes(inner) => inner
            .iter()
            .map(|(k, v)| (bytes(k.as_slice()), bytes(v)))
            .collect(),
        MapStorage::I64Str(inner) => inner
            .iter()
            .map(|(k, v)| (EntryPart::Word(*k), bytes(v)))
            .collect(),
        MapStorage::SkeyVal { entries, .. } => entries
            .iter()
            .map(|(k, v)| {
                // SAFETY: every value word is one the map owns, of the kind `value_kind` names.
                (bytes(k.as_slice()), unsafe {
                    value_part(*v, value_kind, value_desc)
                })
            })
            .collect(),
        MapStorage::EkeyVal { entries } => entries
            .iter()
            .map(|(k, entry)| {
                // SAFETY: every value word is one the map owns, of the kind `value_kind` names.
                (bytes(k.as_slice()), unsafe {
                    value_part(entry.value, value_kind, value_desc)
                })
            })
            .collect(),
    }
}

/// Structural equality of two maps: equal when they hold the same entries,
/// whatever order those went in and whichever storage each side settled into.
/// `value_kind` names how a bare value word is read - see `map_value_kind`.
///
/// A `f64` value compares as the float it spells, so a map holding a NaN is
/// unequal to itself, exactly as the scalar is.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_eq(
    a: *const GosMap,
    b: *const GosMap,
    value_kind: i64,
    value_desc: *const c_char,
) -> i64 {
    ffi_entry!({
        if std::ptr::eq(a, b) {
            return 1;
        }
        if a.is_null() || b.is_null() {
            return 0;
        }
        // SAFETY: `a` is this shim's `Map` argument, non-null (checked above) and live for the
        // call (C-ABI contract).
        let xa = unsafe { map_entry_parts(&*a, value_kind, value_desc) };
        // SAFETY: `b` is this shim's `Map` argument, non-null (checked above) and live for the
        // call (C-ABI contract).
        let xb = unsafe { map_entry_parts(&*b, value_kind, value_desc) };
        if xa.len() != xb.len() {
            return 0;
        }
        let rhs: std::collections::HashMap<&EntryPart, &EntryPart> =
            xb.iter().map(|(k, v)| (k, v)).collect();
        for (key, value) in &xa {
            let Some(other) = rhs.get(key) else {
                return 0;
            };
            let same = if value_kind == map_value_kind::FLOAT {
                match (value, other) {
                    (EntryPart::Word(x), EntryPart::Word(y)) => {
                        f64::from_bits(*x as u64) == f64::from_bits(*y as u64)
                    }
                    _ => value == *other,
                }
            } else {
                value == *other
            };
            if !same {
                return 0;
            }
        }
        1
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_map_new(_key_bytes: u32, _val_bytes: u32) -> *mut GosMap {
    ffi_entry!({
        crate::c_abi::ledger::map_inc();
        map_handle(GosMap {
            len_cache: MapLen::new(0),
            storage: BiasedLock::new(MapTable::own(MapStorage::Empty)),
            value_owner: AtomicU8::new(MAP_VALUE_NONE),
            float_keys: std::sync::atomic::AtomicBool::new(false),
            ordered: AtomicU8::new(MAP_HASHED),
            user_cmp: std::sync::atomic::AtomicUsize::new(0),
            user_cmp_form: std::sync::atomic::AtomicU8::new(0),
            held_keys: std::sync::atomic::AtomicBool::new(false),
            extra_holders: AtomicU32::new(0),
        })
    })
}

/// Pre-sized constructor: avoids the doubling chain (~22 reallocs
/// for ~5M inserts) when the caller has an upper bound. Picks the
/// initial typed shape from the byte sizes - both 8 → I64I64,
/// otherwise the byte-erased generic shape that promotes lazily.
/// Pre-sizing avoids the doubling chain on counter-style hot
/// loops where the caller knows the total entry count.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_map_new_with_capacity(
    key_bytes: u32,
    val_bytes: u32,
    cap: i64,
) -> *mut GosMap {
    ffi_entry_passthrough!({
        // An inferred loop bound may ultimately come from untrusted input.
        // Keep preallocation an optimisation rather than an allocation-DoS;
        // subsequent inserts retain ordinary map growth semantics.
        const MAX_PREALLOCATED_CAPACITY: usize = 1 << 24;
        if cap < 0 {
            crate::c_abi::panic::panic_text(
                "HashMap::with_capacity: capacity must be non-negative",
            );
        }
        let cap = (cap as usize).min(MAX_PREALLOCATED_CAPACITY);
        let storage = if key_bytes == 8 && val_bytes == 8 {
            MapStorage::I64I64(Table::with_capacity(cap))
        } else {
            MapStorage::Empty
        };
        crate::c_abi::ledger::map_inc();
        map_handle(GosMap {
            len_cache: MapLen::new(0),
            storage: BiasedLock::new(MapTable::own(storage)),
            value_owner: AtomicU8::new(MAP_VALUE_NONE),
            float_keys: std::sync::atomic::AtomicBool::new(false),
            ordered: AtomicU8::new(MAP_HASHED),
            user_cmp: std::sync::atomic::AtomicUsize::new(0),
            user_cmp_form: std::sync::atomic::AtomicU8::new(0),
            held_keys: std::sync::atomic::AtomicBool::new(false),
            extra_holders: AtomicU32::new(0),
        })
    })
}

/// Typed pre-sized constructor for the source-visible map layouts. The older
/// width-only constructor cannot distinguish scalar, string, and byte-vector
/// values. Unknown kinds retain lazy generic storage.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_map_new_with_capacity_typed(
    key_kind: u32,
    val_kind: u32,
    cap: i64,
) -> *mut GosMap {
    ffi_entry_passthrough!({
        const MAX_PREALLOCATED_CAPACITY: usize = 1 << 24;
        if cap < 0 {
            crate::c_abi::panic::panic_text(
                "HashMap::with_capacity: capacity must be non-negative",
            );
        }
        let cap = (cap as usize).min(MAX_PREALLOCATED_CAPACITY);
        let storage = match (key_kind, val_kind) {
            (0, 0) => MapStorage::I64I64(Table::with_capacity(cap)),
            (1, 0) => MapStorage::StrI64(Table::with_capacity(cap)),
            (0, 1) => MapStorage::I64Str(Table::with_capacity(cap)),
            (1, 1) => MapStorage::StrStr(Table::with_capacity(cap)),
            _ => MapStorage::Empty,
        };
        crate::c_abi::ledger::map_inc();
        map_handle(GosMap {
            len_cache: MapLen::new(0),
            storage: BiasedLock::new(MapTable::own(storage)),
            value_owner: AtomicU8::new(MAP_VALUE_NONE),
            float_keys: std::sync::atomic::AtomicBool::new(false),
            ordered: AtomicU8::new(MAP_HASHED),
            user_cmp: std::sync::atomic::AtomicUsize::new(0),
            user_cmp_form: std::sync::atomic::AtomicU8::new(0),
            held_keys: std::sync::atomic::AtomicBool::new(false),
            extra_holders: AtomicU32::new(0),
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_len(m: *const GosMap) -> i64 {
    ffi_entry!({
        if m.is_null() {
            return 0;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { (*m).len_cache.get() }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert(m: *mut GosMap, key: *const u8, val: *const u8) {
    ffi_entry!({
        if m.is_null() || key.is_null() || val.is_null() {
            return;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        // SAFETY: `key` is this shim's 8-byte key argument (C-ABI contract).
        let k = unsafe { std::slice::from_raw_parts(key, 8) }.to_vec();
        // SAFETY: `val` is this shim's 8-byte value argument (C-ABI contract).
        let v = unsafe { std::slice::from_raw_parts(val, 8) }.to_vec();
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::Bytes(Table::for_order(map.byte_order()));
        }
        let MapStorage::Bytes(inner) = &mut *storage else {
            return;
        };
        if inner.insert(k.into(), v.into_boxed_slice()).is_none() {
            map.len_cache.add(1);
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_get(
    m: *const GosMap,
    key: *const u8,
    val_out: *mut u8,
) -> i32 {
    ffi_entry_passthrough!({
        if m.is_null() || key.is_null() || val_out.is_null() {
            return 0;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        // SAFETY: `key` is this shim's 8-byte key argument (C-ABI contract).
        let k = unsafe { std::slice::from_raw_parts(key, 8) };
        let storage = map.storage.read();
        let MapStorage::Bytes(inner) = &*storage else {
            // Answering 0 here would read as "no such key", which is a
            // different fact: this map holds its entries in a shape this
            // reader does not know, so the caller was compiled against a
            // storage the map never took.
            drop(storage);
            crate::c_abi::panic::panic_text(
                "map read reached a storage shape this accessor does not handle",
            );
        };
        if let Some(v) = inner.get(ByteKeyRef::new(k)) {
            // SAFETY: every value in `Bytes` storage is the 8 bytes `gos_rt_map_insert` stored,
            // and `val_out` addresses an 8-byte slot (C-ABI contract).
            unsafe {
                std::ptr::copy_nonoverlapping(v.as_ptr(), val_out, v.len());
            }
            1
        } else {
            0
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_or_i64(m: *const GosMap, key: i64, default: i64) -> i64 {
    ffi_entry!({
        if m.is_null() {
            return default;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        match &*storage {
            MapStorage::I64I64(inner) => inner.get(&key).copied().unwrap_or(default),
            _ => default,
        }
    })
}

/// `get_or` for string-keyed, i64-valued maps. Mirrors
/// `gos_rt_map_get_or_i64` but hashes the key via the same UTF-8
/// byte slice the `_str_i64` insert path uses, so an `insert(k, v)`
/// followed by `get_or(k, d)` round-trips.
#[inline]
unsafe fn map_get_or_str_i64_impl(m: *const GosMap, key: *const c_char, default: i64) -> i64 {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return default;
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        // SAFETY: `key` is null or a live string body, per this `unsafe fn`'s caller, which
        // `gos_str_arg_bytes` accepts.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        map_get_or_str_i64_bytes(map, key_bytes, default)
    })
}

/// `get_or` on a string-keyed, word-valued map, by the key's bytes.
fn map_get_or_str_i64_bytes(map: &GosMap, key_bytes: &[u8], default: i64) -> i64 {
    crate::c_abi::ledger::map_str_probe();
    let storage = map.storage.read();
    match &*storage {
        MapStorage::StrI64(inner) => inner
            .get(ByteKeyRef::new(key_bytes))
            .copied()
            .unwrap_or(default),
        _ => default,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_or_str_i64(
    m: *const GosMap,
    key: *const c_char,
    default: i64,
) -> i64 {
    // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract), which
    // the implementation accepts.
    unsafe { map_get_or_str_i64_impl(m, key, default) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_or_typed_str_i64(
    m: *const GosMap,
    key: *const c_char,
    default: i64,
) -> i64 {
    // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract), which
    // the implementation accepts.
    unsafe { map_get_or_str_i64_impl(m, key, default) }
}

/// `get_or` for string-keyed, string-valued maps. Returns a fresh
/// GC-allocated `*mut c_char` for the stored value, or a copy of
/// `default`'s bytes when the key is absent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_or_str_str(
    m: *const GosMap,
    key: *const c_char,
    default: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        let default_bytes: &[u8] = if default.is_null() {
            b""
        } else {
            // SAFETY: `default` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(default) }
        };
        if m.is_null() || key.is_null() {
            return alloc_cstring(default_bytes);
        }
        // SAFETY: `key` is a String argument from compiled code, null or a live string body for the whole call.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        map_get_or_str_str_bytes(unsafe { &*m }, key_bytes, default_bytes)
    })
}

/// `get_or` on a `Map<String, String>` whose key arrives as bytes.
fn map_get_or_str_str_bytes(map: &GosMap, key_bytes: &[u8], default_bytes: &[u8]) -> *mut c_char {
    let storage = map.storage.read();
    let MapStorage::StrStr(inner) = &*storage else {
        return alloc_cstring(default_bytes);
    };
    match inner.get(ByteKeyRef::new(key_bytes)) {
        Some(v) => alloc_cstring(v),
        None => alloc_cstring(default_bytes),
    }
}

/// `m.get_or(s.substring(start, end), default)`, or with the key's `trim()`
/// when `trim` is nonzero, without building the substring.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_or_substring_str_str(
    m: *const GosMap,
    s: *const c_char,
    start: i64,
    end: i64,
    trim: i64,
    default: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        let default_bytes: &[u8] = if default.is_null() {
            b""
        } else {
            // SAFETY: `default` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(default) }
        };
        if m.is_null() {
            return alloc_cstring(default_bytes);
        }
        let key: &[u8] = if s.is_null() {
            b""
        } else {
            // SAFETY: `s` is a String argument from compiled code, live for the whole call.
            unsafe { substring_key(s, start, end, trim != 0) }
        };
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the
        // whole call.
        map_get_or_str_str_bytes(unsafe { &*m }, key, default_bytes)
    })
}

/// `get_or` for i64-keyed, string-valued maps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_or_i64_str(
    m: *const GosMap,
    key: i64,
    default: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        let default_bytes: &[u8] = if default.is_null() {
            b""
        } else {
            // SAFETY: `default` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(default) }
        };
        if m.is_null() {
            return alloc_cstring(default_bytes);
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        let MapStorage::I64Str(inner) = &*storage else {
            return alloc_cstring(default_bytes);
        };
        match inner.get(&key) {
            Some(v) => alloc_cstring(v),
            None => alloc_cstring(default_bytes),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_i64_i64(m: *mut GosMap, key: i64, val: i64) {
    ffi_entry!({
        if m.is_null() {
            return;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::I64I64(Table::for_order(map.word_order()));
        }
        let MapStorage::I64I64(inner) = &mut *storage else {
            return;
        };
        let copies = owner_copies_on_share(map_value_owner(map));
        let val = if copies {
            // SAFETY: `val` is a value of the map's value class, whose share this copy takes.
            unsafe { share_owned_value(map, val) }
        } else {
            val
        };
        let prev = inner.insert(key, val);
        if prev.is_none() {
            map.len_cache.add(1);
        }
        let owns_values = map_has_owned_values(map);
        let replaced = prev.filter(|old| *old != val);
        // The entry keeps this word, so the map takes a share of it here -
        // the same exchange the string-keyed insert makes. Minting it in the
        // runtime rather than at the call site covers every spelling that
        // reaches a map: a literal, a method call, and the free form. A table
        // value took its copy above.
        if owns_values
            && !copies
            && !owner_takes_moved_values(map_value_owner(map))
            && (replaced.is_some() || prev.is_none())
        {
            // SAFETY: `val` is a value of the map's value class, whose share the map now keeps.
            unsafe { share_owned_value(map, val) };
        }
        if owns_values && let Some(old) = replaced {
            // SAFETY: `old` is the value the insert replaced, whose share the map held.
            unsafe { release_owned_value(map, old) };
        }
    });
}

/// Builds a canonical by-value key for an aggregate from its flat slot buffer,
/// driven by a per-slot layout descriptor: `'s'` = an 8-byte scalar (read
/// inline), `'S'` = a `String` pointer (dereferenced; its length-prefixed
/// content is folded in). Nested all-scalar structs inline their slots, so
/// they appear as runs of `'s'`. The result is identical for two equal values
/// at distinct allocations, matching the VM's value-keying.
pub(crate) unsafe fn build_skey_for_set(key: *const u8, desc: *const c_char) -> Option<Vec<u8>> {
    if key.is_null() || desc.is_null() {
        return None;
    }
    // SAFETY: `desc` is non-null (checked above) and a live descriptor string (this `unsafe fn`'s
    // caller).
    let desc = unsafe { crate::c_abi::gos_str_arg_bytes(desc) };
    let mut out = Vec::with_capacity(desc.len() * 8);
    // SAFETY: `key` is non-null (checked above) and holds the slots `desc` describes (this
    // `unsafe fn`'s caller).
    unsafe { encode_skey(key, desc, &mut Vec::new(), &mut out) }?;
    Some(out)
}

/// Appends the canonical encoding of the slots at `key`, laid out as `desc`
/// describes, to `out`. A `B` slot folds in a presence word and then, when it
/// names a payload, that payload's own encoding, so equal payloads boxed at
/// distinct addresses key alike.
///
/// # Safety
/// `key` addresses live slots laid out as `desc` describes.
unsafe fn encode_skey<'d>(
    key: *const u8,
    desc: &'d [u8],
    enclosing: &mut Vec<&'d [u8]>,
    out: &mut Vec<u8>,
) -> Option<()> {
    let mut boxed = crate::c_abi::slot_key::desc_boxed(desc).into_iter();
    let mut off = 0usize;
    for &c in crate::c_abi::slot_key::desc_slots(desc) {
        // SAFETY: `off` is below the descriptor's slot count times eight, inside the key's slots.
        let slot = unsafe { key.add(off) };
        match c {
            // An `R` slot is the node holding a record, keyed by the record's
            // content as a `B` slot's payload is.
            // An `N` slot is an `Option` held in one word: null for `None`,
            // keyed by presence and content as a `B` slot is.
            b'B' | b'N' | b'R' => {
                let inner = boxed.next()?;
                // SAFETY: `slot` addresses one 8-byte slot of the key.
                let raw = unsafe { crate::c_abi::vec::slot_read_word(slot) }.expose_provenance();
                let payload: *const u8 = std::ptr::with_exposed_provenance(raw);
                if payload.is_null() {
                    out.extend_from_slice(&0u64.to_le_bytes());
                } else {
                    out.extend_from_slice(&1u64.to_le_bytes());
                    // SAFETY: a non-null `B` slot names a live payload laid out as `inner`.
                    unsafe { encode_skey_nested(payload, inner, enclosing, out) }?;
                }
            }
            // A `T` slot is an enum's node, keyed by its discriminant and that
            // variant's payload. A digit is a node of an enclosing enum, that
            // many levels out.
            b'T' | b'0'..=b'9' => {
                let (variants, depth) = if c == b'T' {
                    (boxed.next()?, enclosing.len())
                } else {
                    let depth = enclosing.len().checked_sub(usize::from(c - b'0') + 1)?;
                    (*enclosing.get(depth)?, depth)
                };
                // SAFETY: `slot` addresses one 8-byte slot of the key.
                let raw = unsafe { crate::c_abi::vec::slot_read_word(slot) }.expose_provenance();
                // SAFETY: the slot holds a live enum node or a payload-less variant's tag.
                let (disc, payload) = unsafe { enum_node_parts(raw) };
                out.extend_from_slice(&u64::from(disc).to_le_bytes());
                let layouts = crate::c_abi::slot_key::desc_boxed(variants);
                let layout = *layouts.get(usize::from(disc))?;
                let mut around = enclosing[..depth].to_vec();
                around.push(variants);
                if !layout.is_empty() {
                    // SAFETY: a variant with fields has a payload, laid out as `layout`.
                    unsafe { encode_skey_nested(payload, layout, &mut around, out) }?;
                }
            }
            // An `X` slot is a `Result`'s discriminant, and the `x` slot after
            // it the payload, laid out as that variant's descriptor says.
            b'X' => {
                let variants = boxed.next()?;
                // SAFETY: `slot` addresses one 8-byte slot of the key.
                let disc = unsafe { crate::c_abi::vec::slot_read_word(slot) }.expose_provenance();
                out.extend_from_slice(&(disc as u64).to_le_bytes());
                let layouts = crate::c_abi::slot_key::desc_boxed(variants);
                let layout = *layouts.get(disc)?;
                // SAFETY: the payload slot follows the discriminant's, laid out as `layout`.
                unsafe { encode_skey_nested(slot.add(8), layout, enclosing, out) }?;
            }
            b'x' => {}
            b's' | b'u' | b'f' | b'w' | b'i' | b'n' => {
                // SAFETY: `slot` addresses one 8-byte slot of the key.
                out.extend_from_slice(unsafe { std::slice::from_raw_parts(slot, 8) });
            }
            b'S' => {
                // The string field holds a cstring pointer exposed as an
                // integer by the flat-slot ABI; recover its provenance.
                // SAFETY: `slot` addresses one 8-byte slot of the key.
                let raw = unsafe { crate::c_abi::vec::slot_read_word(slot) }.expose_provenance();
                let sptr: *const c_char = std::ptr::with_exposed_provenance(raw);
                if sptr.is_null() {
                    out.extend_from_slice(&0u64.to_le_bytes());
                } else {
                    // SAFETY: a non-null `S` slot holds a live string body.
                    let bytes = unsafe { crate::c_abi::gos_str_arg_bytes(sptr) };
                    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                    out.extend_from_slice(bytes);
                }
            }
            // A packed tuple folds each element as the word it widens to, so
            // keys compare and order element by element.
            b'P' => {
                let inner = boxed.next()?;
                for leaf in packed_key_leaves(inner)? {
                    // SAFETY: the leaf lies inside the packed value starting at `slot`.
                    let word = unsafe { leaf.read(slot) };
                    out.extend_from_slice(&word.to_le_bytes());
                }
            }
            b'p' => {}
            // A sequence whose elements are not plain bytes (strings,
            // aggregates) folds its length, then each element's own encoding
            // under the descriptor that follows the `|`.
            b'E' => {
                let inner = boxed.next()?;
                // SAFETY: `slot` addresses one 8-byte slot of the key.
                let raw = unsafe { crate::c_abi::vec::slot_read_word(slot) }.expose_provenance();
                let vec: *const crate::c_abi::GosVec = std::ptr::with_exposed_provenance(raw);
                if vec.is_null() {
                    out.extend_from_slice(&0u64.to_le_bytes());
                } else {
                    // SAFETY: a non-null `E` slot holds a live `Vec`.
                    let v = unsafe { &*vec };
                    let len = v.len.max(0) as usize;
                    let stride = v.elem_bytes as usize;
                    if crate::c_abi::slot_key::desc_elem_stride(inner) != stride {
                        return None;
                    }
                    out.extend_from_slice(&(len as u64).to_le_bytes());
                    for i in 0..len {
                        // SAFETY: `i` is below the vec's length, so the element lies
                        // inside its buffer, laid out as `inner` describes.
                        unsafe {
                            encode_skey_nested(
                                v.ptr.as_ptr().add(i * stride),
                                inner,
                                enclosing,
                                out,
                            )
                        }?;
                    }
                }
            }
            // A sequence field folds by content: its length, then the bytes
            // its elements occupy, so two equal sequences at distinct
            // allocations key one slot exactly as the interpreter's
            // by-value keying does.
            b'V' | b'U' | b'F' => {
                // SAFETY: `slot` addresses one 8-byte slot of the key.
                let raw = unsafe { crate::c_abi::vec::slot_read_word(slot) }.expose_provenance();
                let vec: *const crate::c_abi::GosVec = std::ptr::with_exposed_provenance(raw);
                if vec.is_null() {
                    out.extend_from_slice(&0u64.to_le_bytes());
                    out.extend_from_slice(&8u64.to_le_bytes());
                } else {
                    // SAFETY: a non-null `V` slot holds a live `Vec`.
                    let v = unsafe { &*vec };
                    let len = v.len.max(0) as usize;
                    // A narrow integer, `char`, or `f32` element folds as the word it
                    // reads as, so one value keys one slot whether its vector
                    // packs it or holds it whole, and a signed element orders
                    // by its sign. `u8` and `bool` keep the byte that every
                    // vector of them holds.
                    let packed_scalar = matches!(
                        v.elem_kind,
                        crate::c_abi::vec::vec_elem_kind::SIGNED
                            | crate::c_abi::vec::vec_elem_kind::F32
                    ) || (v.elem_kind
                        == crate::c_abi::vec::vec_elem_kind::PRIMITIVE
                        && matches!(v.elem_bytes, 2 | 4));
                    if packed_scalar {
                        out.extend_from_slice(&(len as u64).to_le_bytes());
                        out.extend_from_slice(&8u64.to_le_bytes());
                        for i in 0..len {
                            // SAFETY: `i` is below the vec's length.
                            let word = unsafe { crate::c_abi::vec::vec_elem_load_i64(v, i as i64) };
                            out.extend_from_slice(&word.to_le_bytes());
                        }
                        off += 8;
                        continue;
                    }
                    let stride = (v.elem_bytes as usize).max(1);
                    out.extend_from_slice(&(len as u64).to_le_bytes());
                    out.extend_from_slice(&(stride as u64).to_le_bytes());
                    if !v.ptr.is_null() {
                        // SAFETY: a `Vec` holds `len` elements of `stride` bytes at `ptr`
                        // (non-null, checked above).
                        out.extend_from_slice(unsafe {
                            std::slice::from_raw_parts(v.ptr.as_ptr(), len * stride)
                        });
                    }
                }
            }
            _ => return None,
        }
        off += 8;
    }
    Some(())
}

/// [`encode_skey`] for a value inside the one being encoded, on a stack with
/// room for it: a key nests as deep as the program built it.
///
/// # Safety
/// As [`encode_skey`].
unsafe fn encode_skey_nested<'d>(
    key: *const u8,
    desc: &'d [u8],
    enclosing: &mut Vec<&'d [u8]>,
    out: &mut Vec<u8>,
) -> Option<()> {
    // SAFETY: this `unsafe fn`'s contract, handed on unchanged.
    gossamer_coro::with_room(|| unsafe { encode_skey(key, desc, enclosing, out) })
}

/// The discriminant of an enum's word and the address of its payload, which is
/// null for a variant stored as a tag alone.
///
/// # Safety
/// `raw` is the address of a live enum node with its tag bits, or a tag alone.
unsafe fn enum_node_parts(raw: usize) -> (u8, *const u8) {
    let node: *mut u8 = std::ptr::with_exposed_provenance_mut(raw);
    let base = crate::c_abi::rc::untag_rc(node);
    let tag = raw & 7;
    if base.is_null() || tag != 0 {
        return ((tag >> 1) as u8, base.cast_const());
    }
    // SAFETY: an untagged node carries its discriminant in the header byte three below the payload.
    (unsafe { *base.sub(3) }, base.cast_const())
}

/// The bytes `m` keys an aggregate by: the slots the key type's own `cmp`
/// reads for a map ordered by one, and the content encoding that hashes and
/// compares by value otherwise.
unsafe fn skey_bytes(m: *const GosMap, key: *const u8, desc: *const c_char) -> Option<Vec<u8>> {
    if !m.is_null() && !desc.is_null() {
        // SAFETY: `desc` is non-null (checked above) and a live descriptor string (this
        // `unsafe fn`'s caller).
        let desc = unsafe { crate::c_abi::gos_str_arg_bytes(desc) };
        if desc_holds_nodes(desc) {
            // SAFETY: `m` is non-null (checked above) and a live `Map` (this `unsafe fn`'s
            // caller).
            unsafe { &*m }.held_keys.store(true, Ordering::Release);
        }
    }
    // SAFETY: `m` is non-null (checked first) and, per this `unsafe fn`'s caller, a live `Map`.
    if !m.is_null() && unsafe { &*m }.keys_are_slots() {
        if key.is_null() || desc.is_null() {
            return None;
        }
        // SAFETY: `desc` is this shim's descriptor argument, null or live for the call.
        let width = unsafe { crate::c_abi::slot_key::desc_width(desc) };
        // SAFETY: the key names an aggregate of the slots the descriptor
        // counts, which is the width the comparator reads.
        return Some(unsafe { std::slice::from_raw_parts(key, width) }.to_vec());
    }
    // SAFETY: this `unsafe fn`'s caller passes `key` and `desc` live or null, which `build_skey`
    // accepts.
    unsafe { build_skey(key, desc) }
}

/// The bytes `m` keys an enum by: the node the key type's own `cmp` reads for
/// a map ordered by one, and the canonical discriminant-and-payload encoding
/// otherwise.
unsafe fn ekey_bytes(m: *const GosMap, node: *mut u8, desc: *const i64) -> Option<Vec<u8>> {
    // SAFETY: `m` is non-null (checked first) and, per this `unsafe fn`'s caller, a live `Map`.
    if !m.is_null() && unsafe { &*m }.keys_are_slots() {
        return Some((node as usize as i64).to_le_bytes().to_vec());
    }
    // SAFETY: this `unsafe fn`'s caller passes `node` and `desc` as a live enum node and its
    // descriptor.
    unsafe { enum_canonical_bytes(node, desc) }
}

/// Whether keys under `desc` hold, at any depth, the node of a value with
/// `impl Drop` or of an enum (an `R` or a `T` slot), which a map keeps as the
/// key's slots.
pub(crate) fn desc_holds_nodes(desc: &[u8]) -> bool {
    desc.iter().any(|slot| matches!(slot, b'R' | b'T'))
}

/// Orders two keys stored as their own slots by their content under `desc`,
/// as the canonical encodings of the two compare.
pub(crate) fn held_key_cmp(a: &[u8], b: &[u8], desc: &[u8]) -> std::cmp::Ordering {
    let encode = |slots: &[u8]| {
        let mut out = Vec::with_capacity(slots.len());
        // SAFETY: a held key's slots are live words laid out as `desc` describes, each `R`
        // slot a node holding its record.
        let _ = unsafe { encode_skey(slots.as_ptr(), desc, &mut Vec::new(), &mut out) };
        out
    };
    skey_order_cmp(&encode(a), &encode(b), desc)
}

unsafe fn build_skey(key: *const u8, desc: *const c_char) -> Option<Vec<u8>> {
    // SAFETY: this `unsafe fn`'s caller passes `key`, `desc` live or null, which
    // `build_skey_for_set` accepts.
    unsafe { build_skey_for_set(key, desc) }
}

/// Struct-keyed insert: keys by the aggregate's content (per `desc`) rather
/// than its pointer, so two equal values share a slot, matching the VM. `val`
/// is the 8-byte value word (an `i64`, or a pointer for `String` / struct
/// values).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_skey(
    m: *mut GosMap,
    key: *const u8,
    desc: *const c_char,
    val: i64,
) {
    ffi_entry!({
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        unsafe { insert_skey_entry(m, key, desc, val, true) };
        // SAFETY: `key` is the moved aggregate this consuming insert received, laid out as `desc`
        // describes (C-ABI contract).
        unsafe { consume_moved_skey(key, desc) };
    });
}

/// Gives back the shares the counted slots of a moved aggregate key carry. The
/// map keys an entry by the bytes `build_skey` folds out of those slots, so no
/// entry keeps the key's own `String` or `Vec`.
pub(crate) unsafe fn consume_moved_skey(key: *const u8, desc: *const c_char) {
    if key.is_null() || desc.is_null() {
        return;
    }
    // SAFETY: `desc` is non-null (checked above) and a live descriptor string (this `unsafe fn`'s
    // caller).
    let desc = unsafe { crate::c_abi::gos_str_arg_bytes(desc) };
    // SAFETY: each index is below the descriptor's slot count, inside the key's slots.
    let word_of = |index: usize| unsafe { crate::c_abi::vec::slot_read_word(key.add(index * 8)) };
    for slot in crate::c_abi::slot_key::owned_slots(desc) {
        if !slot.is_live(|index| word_of(index).expose_provenance() as i64) {
            continue;
        }
        let raw = word_of(slot.word).expose_provenance();
        let kind = slot.letter;
        match kind {
            b'R' | b'T' | b'0'..=b'9' => {
                let node: *mut u8 = std::ptr::with_exposed_provenance_mut(raw);
                // SAFETY: an `R` slot holds null or a counted node, and the moved
                // key's share of it is this call's to give back.
                unsafe { crate::c_abi::rc::gos_rt_rc_release(node) };
            }
            b'B' | b'N' => {
                let payload: *mut u8 = std::ptr::with_exposed_provenance_mut(raw);
                // A `B` slot holds null or a payload word; the blob it names
                // carries the moved share this call consumes.
                if !payload.is_null()
                    // SAFETY: `payload` is a non-null candidate the blob probe accepts.
                    && unsafe { crate::c_abi::rc::copy_blob::is_copy_blob(payload) }
                {
                    // SAFETY: `payload` is a copy blob holding the moved key's share.
                    unsafe { crate::c_abi::rc::gos_rt_rc_release(payload) };
                }
            }
            b'S' => {
                let text: *mut c_char = std::ptr::with_exposed_provenance_mut(raw);
                if !text.is_null() {
                    // SAFETY: a non-null `S` slot holds a moved string share this call consumes.
                    unsafe { crate::c_abi::string::consume_moved_string_typed(text) };
                }
            }
            b'V' | b'U' | b'F' | b'E' => {
                let vec: *mut crate::c_abi::GosVec = std::ptr::with_exposed_provenance_mut(raw);
                // SAFETY: a `V` slot holds null or a moved `Vec` share this call consumes.
                unsafe { gos_rt_vec_free(vec) };
            }
            _ => {}
        }
    }
}

/// Stores `val` under the aggregate key at `key`. With `retain_value`, an
/// owning map takes a share of a value word it did not already hold; without
/// it, the caller has already handed the map that share.
unsafe fn insert_skey_entry(
    m: *mut GosMap,
    key: *const u8,
    desc: *const c_char,
    val: i64,
    retain_value: bool,
) {
    {
        // SAFETY: this `unsafe fn`'s caller passes `m`, `key`, `desc` live or null, which
        // `skey_bytes` accepts.
        let Some(k) = (unsafe { skey_bytes(m, key, desc) }) else {
            return;
        };
        if m.is_null() {
            return;
        }
        // SAFETY: the caller supplies a live descriptor c-string.
        let desc_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(desc) };
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map` not otherwise accessed during the call.
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::SkeyVal {
                entries: Table::for_order(map.skey_order(desc_bytes)),
                desc: desc_bytes.into(),
            };
        }
        let MapStorage::SkeyVal { entries, .. } = &mut *storage else {
            return;
        };
        let key_slots = map.keys_are_slots();
        let copies = retain_value && owner_copies_on_share(map_value_owner(map));
        let val = if copies {
            // SAFETY: `val` is a value of the map's value class, whose share this copy takes.
            unsafe { share_owned_value(map, val) }
        } else {
            val
        };
        let prev = entries.insert(k.clone().into(), val);
        if prev.is_none() {
            map.len_cache.add(1);
            if key_slots {
                // The stored key is the caller's slots, so the map takes a
                // share of each word they name; an equal key already stored
                // stays, and the slots handed in this time name words the
                // caller still holds.
                // SAFETY: the slots hold the words the descriptor names.
                unsafe { crate::c_abi::slot_key::retain_slots(&k, Some(desc_bytes), false) };
            }
        }
        // The entry keeps this word, so the map takes a share of it here -
        // the same exchange the scalar- and string-keyed inserts make. The
        // inserting frame gives its own share back at the call site, and the
        // entry's death (an overwrite, a removal, or the map's own free)
        // gives back the one taken here.
        let owns_values = map_has_owned_values(map);
        let replaced = prev.filter(|old| *old != val);
        if retain_value
            && owns_values
            && !copies
            && !owner_takes_moved_values(map_value_owner(map))
            && (replaced.is_some() || prev.is_none())
        {
            // SAFETY: `val` is a value of the map's value class; this takes the map's own share
            // of it.
            unsafe { share_owned_value(map, val) };
        }
        if owns_values && let Some(old) = replaced {
            // SAFETY: `old` is a value the map held a share of, which it gives back here.
            unsafe { release_owned_value(map, old) };
        }
    }
}

/// Struct-keyed lookup. Returns `Option<i64>` in the `gos_rt_result_new`
/// i128 layout (0 = Some, 1 = None), matching [`gos_rt_map_get_i64_opt`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_skey_opt(
    m: *const GosMap,
    key: *const u8,
    desc: *const c_char,
) -> i128 {
    ffi_entry!({
        let none = gos_rt_result_new(1, 0);
        // SAFETY: `m`, `key`, `desc` are this shim's arguments, live for the call (C-ABI
        // contract) or null, which `skey_bytes` accepts.
        let Some(k) = (unsafe { skey_bytes(m, key, desc) }) else {
            return none;
        };
        if m.is_null() {
            return none;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        let payload: Option<i64> = match &*storage {
            MapStorage::SkeyVal { entries, .. } => {
                entries.get(ByteKeyRef::new(k.as_slice())).copied()
            }
            _ => None,
        };
        // The caller's option holder receives a share of its own.
        match payload {
            // SAFETY: `v` is a value the map owns; the caller's holder receives a share of its
            // own.
            Some(v) => unsafe { gos_rt_result_new(0, lend_owned_value(map, v)) },
            None => none,
        }
    })
}

/// Struct-keyed membership test (for `HashSet` of structs).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_contains_skey(
    m: *const GosMap,
    key: *const u8,
    desc: *const c_char,
) -> bool {
    ffi_entry!({
        // SAFETY: `m`, `key`, `desc` are this shim's arguments, live for the call (C-ABI
        // contract) or null, which `skey_bytes` accepts.
        let Some(k) = (unsafe { skey_bytes(m, key, desc) }) else {
            return false;
        };
        if m.is_null() {
            return false;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        match &*storage {
            MapStorage::SkeyVal { entries, .. } => {
                entries.contains_key(ByteKeyRef::new(k.as_slice()))
            }
            _ => false,
        }
    })
}

/// `count + by` for a counter whose value type spans `lo..=hi`: the
/// language's addition, which raises the overflow panic where the sum leaves
/// that type, before the counter changes.
#[inline]
pub(crate) fn counter_sum(count: i64, by: i64, lo: i64, hi: i64) -> i64 {
    match count.checked_add(by) {
        Some(next) if (lo..=hi).contains(&next) => next,
        _ => counter_overflow(),
    }
}

/// The overflow panic of [`counter_sum`], kept out of line so the counting
/// loops that call it stay small.
#[cold]
#[inline(never)]
fn counter_overflow() -> ! {
    crate::c_abi::panic::panic_text("attempt to add with overflow")
}

/// Adds `by` to the counter `slot`, which holds `fresh` when the call has
/// just made it, in a value type spanning `lo..=hi`.
#[inline]
fn bump_counter(slot: &mut i64, fresh: bool, by: i64, lo: i64, hi: i64) -> i64 {
    if !fresh {
        *slot = counter_sum(*slot, by, lo, hi);
    }
    *slot
}

/// Fused increment: `m[k] = m.get_or(k, 0) + by`, with the sum kept within
/// `lo..=hi`, the bounds of the map's value type. Single lock, single hash,
/// single bucket walk.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_inc_i64(
    m: *mut GosMap,
    key: i64,
    by: i64,
    lo: i64,
    hi: i64,
) -> i64 {
    ffi_entry_passthrough!({
        if m.is_null() {
            return 0;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        if (lo, hi) == (i64::MIN, i64::MAX) {
            map_inc_i64_by(map, key, by, |count, by| {
                counter_sum(count, by, i64::MIN, i64::MAX)
            })
        } else {
            map_inc_i64_by(map, key, by, |count, by| counter_sum(count, by, lo, hi))
        }
    })
}

/// The one-probe counter at an integer key, adding with `add`. A new key's
/// first count is checked before its entry joins the table and the length,
/// so a panic leaves both as they were.
#[inline]
fn map_inc_i64_by(map: &GosMap, key: i64, by: i64, add: impl Fn(i64, i64) -> i64) -> i64 {
    let mut storage = map.storage.lock();
    if matches!(*storage, MapStorage::Empty) {
        *storage = MapStorage::I64I64(Table::for_order(map.word_order()));
    }
    let MapStorage::I64I64(inner) = &mut *storage else {
        return 0;
    };
    let mut fresh = false;
    let entry = inner.get_or_insert_with(key, || {
        let first = add(0, by);
        map.len_cache.add(1);
        fresh = true;
        first
    });
    if !fresh {
        *entry = add(*entry, by);
    }
    *entry
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_i64(m: *const GosMap, key: i64) -> i64 {
    ffi_entry!({
        if m.is_null() {
            return 0;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        match &*storage {
            MapStorage::I64I64(inner) => inner.get(&key).copied().unwrap_or(0),
            _ => 0,
        }
    })
}

/// `m.get(k) -> Option<V>` for an i64-keyed map. Returns `*mut GosResult`
/// with `disc=0, payload=value-as-i64` when present, `disc=1, payload=0`
/// when absent. Treats every 8-byte value payload (i64, c-string ptr,
/// struct heap pointer) uniformly: the MIR pin recovers the proper V
/// from the call expression's `Option<V>` Adt substs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_i64_opt(m: *const GosMap, key: i64) -> i128 {
    ffi_entry!({
        if m.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        let payload: Option<i64> = match &*storage {
            MapStorage::I64I64(inner) => inner.get(&key).copied(),
            MapStorage::I64Str(inner) => inner.get(&key).map(|bs| alloc_cstring(bs) as i64),
            _ => None,
        };
        match payload {
            // Owned values: the caller's option holder receives (and later
            // releases) its own share; the map keeps its own.
            // SAFETY: `v` is a value the map owns; the caller's holder receives a share of its
            // own.
            Some(v) if matches!(&*storage, MapStorage::I64I64(_)) => unsafe {
                gos_rt_result_new(0, lend_owned_value(map, v))
            },
            Some(v) => gos_rt_result_new(0, v),
            None => gos_rt_result_new(1, 0),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_contains_key_i64(m: *const GosMap, key: i64) -> bool {
    ffi_entry!({
        if m.is_null() {
            return false;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        match &*storage {
            MapStorage::I64I64(inner) => inner.contains_key(&key),
            MapStorage::I64Str(inner) => inner.contains_key(&key),
            _ => false,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_remove_i64(m: *mut GosMap, key: i64) -> bool {
    ffi_entry!({
        if m.is_null() {
            return false;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        let owned_values = map_has_owned_values(map);
        let removed = match &mut *storage {
            MapStorage::I64I64(inner) => match inner.remove(&key) {
                Some(old) => {
                    if owned_values {
                        // SAFETY: `old` is a value the map held a share of, which it gives back
                        // here.
                        unsafe { release_owned_value(map, old) };
                    }
                    true
                }
                None => false,
            },
            MapStorage::I64Str(inner) => inner.remove(&key).is_some(),
            _ => false,
        };
        if removed {
            map.len_cache.add(-1);
        }
        removed
    })
}

#[inline]
unsafe fn map_insert_str_i64_impl(m: *mut GosMap, key: *const c_char, val: i64, typed_key: bool) {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return;
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map` not otherwise accessed during the call.
        let map = unsafe { &*m };
        crate::c_abi::ledger::map_str_probe();
        // SAFETY: this `unsafe fn`'s caller passes `key` live; non-null, checked above.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::StrI64(Table::for_order(map.byte_order()));
        }
        let MapStorage::StrI64(inner) = &mut *storage else {
            return;
        };
        let copies = owner_copies_on_share(map_value_owner(map));
        let val = if copies {
            // SAFETY: `val` is a value of the map's value class; this takes the map's own share
            // of it.
            unsafe { share_owned_value(map, val) }
        } else {
            val
        };
        let prev = if let Some(slot) = inner.get_mut(ByteKeyRef::new(key_bytes)) {
            Some(std::mem::replace(slot, val))
        } else {
            crate::c_abi::ledger::map_str_key_copy(key_bytes.len());
            inner.insert(crate::c_abi::string::boxed_bytes(key_bytes).into(), val);
            map.len_cache.add(1);
            None
        };
        // Overwriting a copy-blob value (e.g. a `Vec<i64>` handle in a
        // `HashMap<String, Vec<i64>>`): release the map's share of the
        // old word, mirroring the i64/i64 insert path. Gated on the
        // blob-values flag so scalar-valued maps stay untouched.
        let owns_values = map_has_owned_values(map);
        let release_old = if owns_values && prev != Some(val) {
            prev
        } else {
            None
        };
        drop(storage);
        // The entry keeps this word, and the `get` path hands out a share of
        // it beside the map's own, so the entry needs one: without it the
        // first read to be dropped takes the stored object with it.
        if owns_values
            && !copies
            && !owner_takes_moved_values(map_value_owner(map))
            && prev != Some(val)
        {
            // SAFETY: `val` is a value of the map's value class; this takes the map's own share
            // of it.
            unsafe { share_owned_value(map, val) };
        }
        if let Some(old) = release_old {
            // SAFETY: `old` is a value the map held a share of, which it gives back here.
            unsafe { release_owned_value(map, old) };
        }
        // Consuming insert copied the key bytes; release the moved-in gos-string
        // (rc-aware + tag-checked - safe for temps, shared, and literals).
        if typed_key {
            // SAFETY: `key` arrived as a consuming-call argument, so this call owns the share it
            // releases (C-ABI contract).
            unsafe { crate::c_abi::string::consume_moved_string_typed(key.cast_mut()) };
        } else {
            // SAFETY: `key` arrived as a consuming-call argument, so this call owns the share it
            // releases (C-ABI contract).
            unsafe { crate::c_abi::string::consume_moved_string(key.cast_mut()) };
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_str_i64(m: *mut GosMap, key: *const c_char, val: i64) {
    // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract), which
    // the implementation accepts.
    unsafe { map_insert_str_i64_impl(m, key, val, false) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_typed_str_i64(
    m: *mut GosMap,
    key: *const c_char,
    val: i64,
) {
    // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract), which
    // the implementation accepts.
    unsafe { map_insert_str_i64_impl(m, key, val, true) };
}

#[inline]
unsafe fn map_get_str_i64_impl(m: *const GosMap, key: *const c_char) -> i64 {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return 0;
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        crate::c_abi::ledger::map_str_probe();
        // SAFETY: this `unsafe fn`'s caller passes `key` live; non-null, checked above.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        let storage = map.storage.read();
        match &*storage {
            MapStorage::StrI64(inner) => {
                inner.get(ByteKeyRef::new(key_bytes)).copied().unwrap_or(0)
            }
            _ => 0,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_str_i64(m: *const GosMap, key: *const c_char) -> i64 {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `map_get_str_i64_impl` accepts.
    unsafe { map_get_str_i64_impl(m, key) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_typed_str_i64(m: *const GosMap, key: *const c_char) -> i64 {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `map_get_str_i64_impl` accepts.
    unsafe { map_get_str_i64_impl(m, key) }
}

/// `m.get(k) -> Option<V>` for a string-keyed map. Same `*mut GosResult`
/// layout as [`gos_rt_map_get_i64_opt`]: 8-byte payload, MIR pin
/// recovers V from the call's `Option<V>` substs. Inlined into each entry
/// point, as one frame with the lookup it wraps.
#[allow(
    clippy::inline_always,
    reason = "a `get` is one frame around the lookup in each entry point that answers it"
)]
#[inline(always)]
unsafe fn map_get_str_opt_impl(m: *const GosMap, key: *const c_char) -> i128 {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        // SAFETY: this `unsafe fn`'s caller passes `key` live; non-null, checked above.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        // SAFETY: `map` is live for the call (checked above).
        unsafe { map_get_str_opt_bytes(map, key_bytes) }
    })
}

/// `get` on a string-keyed map, by the key's bytes, as an `Option`.
///
/// # Safety
/// `map` is a live map no other thread mutates during the call.
#[inline]
unsafe fn map_get_str_opt_bytes(map: &GosMap, key_bytes: &[u8]) -> i128 {
    // SAFETY: this `unsafe fn`'s caller's contract.
    match unsafe { map_get_str_value(map, key_bytes) } {
        Some(v) => gos_rt_result_new(0, v),
        None => gos_rt_result_new(1, 0),
    }
}

/// The value word `get` answers in its `Some` for the key `key_bytes` of a
/// string-keyed map: a share of a counted value, a fresh copy of a string or
/// byte value, or the scalar itself.
///
/// # Safety
/// `map` is a live map.
#[inline]
pub(crate) unsafe fn map_get_str_value(map: &GosMap, key_bytes: &[u8]) -> Option<i64> {
    let storage = map.storage.read();
    let payload: Option<i64> = match &*storage {
        MapStorage::StrI64(inner) => inner.get(ByteKeyRef::new(key_bytes)).copied(),
        MapStorage::StrStr(inner) | MapStorage::Bytes(inner) => inner
            .get(ByteKeyRef::new(key_bytes))
            .map(|bs| alloc_cstring(bs) as i64),
        _ => None,
    };
    // Handing out a copy-blob value (Vec / struct handle) shares ownership
    // with the caller: retain so the map's later drop and the caller's drop
    // are balanced. The StrStr/Bytes arms allocate a fresh c-string and are
    // not blob-values.
    let shares = matches!(&*storage, MapStorage::StrI64(_));
    let v = payload?;
    if !shares {
        return Some(v);
    }
    // SAFETY: `v` is a value the map owns; the caller's holder receives a share of its own.
    Some(unsafe { lend_owned_value(map, v) })
}

/// Calls `f` with the keys of a string-keyed map, read under its lock, in no
/// particular order. A map holding other keys has none to give.
///
/// # Safety
/// `m` is null or a live map.
pub(crate) unsafe fn with_str_keys<R>(
    m: *const GosMap,
    f: impl FnOnce(&mut dyn Iterator<Item = &[u8]>) -> R,
) -> R {
    if m.is_null() {
        return f(&mut std::iter::empty());
    }
    // SAFETY: `m` is non-null (checked above) and live by this function's contract.
    let map = unsafe { &*m };
    let storage = map.storage.read();
    match &*storage {
        MapStorage::StrI64(inner) => f(&mut inner.keys().map(ByteKey::as_slice)),
        MapStorage::StrStr(inner) | MapStorage::Bytes(inner) => {
            f(&mut inner.keys().map(ByteKey::as_slice))
        }
        _ => f(&mut std::iter::empty()),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_str_opt(m: *const GosMap, key: *const c_char) -> i128 {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `map_get_str_opt_impl` accepts.
    unsafe { map_get_str_opt_impl(m, key) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_typed_str_opt(
    m: *const GosMap,
    key: *const c_char,
) -> i128 {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `map_get_str_opt_impl` accepts.
    unsafe { map_get_str_opt_impl(m, key) }
}

/// The address of the struct value `key` names in the string-keyed map `m`,
/// read in place: no reference is taken, so the caller reads it only while
/// the map stays alive and unwritten. Null when the map holds no such key.
///
/// # Safety
///
/// `m` is null or a live map whose values are struct copies, and `key` null
/// or a live string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_typed_str_view(
    m: *const GosMap,
    key: *const c_char,
) -> *const u8 {
    if m.is_null() || key.is_null() {
        return std::ptr::null();
    }
    // SAFETY: `m` is a live map (this function's contract).
    let map = unsafe { &*m };
    // SAFETY: `key` is a live string (this function's contract).
    let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
    if map_value_owner(map) != MAP_VALUE_RC {
        return std::ptr::null();
    }
    let storage = map.storage.read();
    match &*storage {
        MapStorage::StrI64(inner) => inner
            .get(ByteKeyRef::new(key_bytes))
            .map_or(std::ptr::null(), |&word| {
                std::ptr::with_exposed_provenance(word as usize)
            }),
        _ => std::ptr::null(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_str_str(
    m: *mut GosMap,
    key: *const c_char,
    val: *const c_char,
) {
    ffi_entry!({
        if m.is_null() || key.is_null() || val.is_null() {
            return;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        // SAFETY: `key` is a String argument from compiled code, null or a live string body for the whole call.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        // SAFETY: `val` is a String argument from compiled code, null or a live string body for the whole call.
        let val_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(val) };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::StrStr(Table::for_order(map.byte_order()));
        }
        let MapStorage::StrStr(inner) = &mut *storage else {
            return;
        };
        if let Some(slot) = inner.get_mut(ByteKeyRef::new(key_bytes)) {
            *slot = crate::c_abi::string::boxed_bytes(val_bytes);
        } else {
            inner.insert(
                crate::c_abi::string::boxed_bytes(key_bytes).into(),
                crate::c_abi::string::boxed_bytes(val_bytes),
            );
            map.len_cache.add(1);
        }
        drop(storage);
        // The map copied the key/val bytes into its own storage, so it does not
        // retain the inbound gos-strings. `map_insert` is a consuming call (the
        // drop pass moves its arguments in), so release the originals here -
        // `gos_rt_str_free` is rc-aware and tag-checked: a moved temp is freed,
        // a still-shared string only has its count decremented, and a `.rodata`
        // literal / region string is skipped. Without this the inbound
        // `format!(...)` temporaries leaked once per insert.
        // SAFETY: `key` and `val` arrived as consuming-call arguments, so this call owns the
        // shares it releases (C-ABI contract).
        unsafe {
            crate::c_abi::string::consume_moved_string(key.cast_mut());
            crate::c_abi::string::consume_moved_string(val.cast_mut());
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_str_str(
    m: *const GosMap,
    key: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return empty_cstring();
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        // SAFETY: `key` is a String argument from compiled code, null or a live string body for the whole call.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        let storage = map.storage.read();
        let MapStorage::StrStr(inner) = &*storage else {
            return empty_cstring();
        };
        match inner.get(ByteKeyRef::new(key_bytes)) {
            Some(v) => alloc_cstring(v),
            None => empty_cstring(),
        }
    })
}

// A string-keyed `contains_key` is the probe a dictionary loop makes per
// input byte, and a call left out of line costs it a frame on every probe.
#[allow(
    clippy::inline_always,
    reason = "measured: the per-probe call frame outweighs the hash on short keys"
)]
#[inline(always)]
unsafe fn map_contains_key_str_impl(m: *const GosMap, key: *const c_char) -> bool {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return false;
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        // SAFETY: this `unsafe fn`'s caller passes `key` live; non-null, checked above.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        map_contains_key_str_bytes(map, key_bytes)
    })
}

/// `contains_key` on a string-keyed map, by the key's bytes.
#[allow(
    clippy::inline_always,
    reason = "measured: the per-probe call frame outweighs the hash on short keys"
)]
#[inline(always)]
fn map_contains_key_str_bytes(map: &GosMap, key_bytes: &[u8]) -> bool {
    crate::c_abi::ledger::map_str_probe();
    let storage = map.storage.read();
    match &*storage {
        MapStorage::StrI64(inner) => inner.contains_key(ByteKeyRef::new(key_bytes)),
        MapStorage::StrStr(inner) => inner.contains_key(ByteKeyRef::new(key_bytes)),
        _ => false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_contains_key_str(m: *const GosMap, key: *const c_char) -> bool {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `map_contains_key_str_impl` accepts.
    unsafe { map_contains_key_str_impl(m, key) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_contains_key_typed_str(
    m: *const GosMap,
    key: *const c_char,
) -> bool {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `map_contains_key_str_impl` accepts.
    unsafe { map_contains_key_str_impl(m, key) }
}

#[inline]
unsafe fn map_remove_str_impl(m: *mut GosMap, key: *const c_char) -> bool {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return false;
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map` not otherwise accessed during the call.
        let map = unsafe { &*m };
        // SAFETY: this `unsafe fn`'s caller passes `key` live; non-null, checked above.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        let mut storage = map.storage.lock();
        let owned_values = map_has_owned_values(map);
        let removed = match &mut *storage {
            MapStorage::StrI64(inner) => match inner.remove(ByteKeyRef::new(key_bytes)) {
                Some(old) => {
                    if owned_values {
                        // SAFETY: `old` is a value the map held a share of, which it gives back
                        // here.
                        unsafe { release_owned_value(map, old) };
                    }
                    true
                }
                None => false,
            },
            MapStorage::StrStr(inner) => inner.remove(ByteKeyRef::new(key_bytes)).is_some(),
            _ => false,
        };
        if removed {
            map.len_cache.add(-1);
        }
        removed
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_remove_str(m: *mut GosMap, key: *const c_char) -> bool {
    // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract), which
    // the implementation accepts.
    unsafe { map_remove_str_impl(m, key) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_remove_typed_str(m: *mut GosMap, key: *const c_char) -> bool {
    // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract), which
    // the implementation accepts.
    unsafe { map_remove_str_impl(m, key) }
}

/// `m.inc_at(seq, start, len, by)` for `HashMap<String, i64>` -
/// the zero-allocation analogue of
/// `m.insert(k, m.get_or(k, 0) + by)` where `k = seq[start..start+len]`.
///
/// Mirrors `*m.entry(&seq[i..i+k]).or_insert(0) += by`: the
/// slice is borrowed (zero-copy), the hash table is consulted
/// exactly once, and a `Vec<u8>` is allocated only on the first
/// occurrence of each unique key. Halves the hash work per
/// iteration vs the get_or + insert pair, and avoids any
/// per-iteration scratch allocation for the key.
///
/// Returns the new value at `seq[start..start+len]` (or `by` if
/// the entry is fresh).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_inc_at_str_i64(
    m: *mut GosMap,
    seq: *const c_char,
    start: i64,
    len: i64,
    by: i64,
) -> i64 {
    ffi_entry_passthrough!({
        if start < 0 {
            crate::c_abi::panic::panic_text("HashMap::inc_at: start must be non-negative");
        }
        if len < 0 {
            crate::c_abi::panic::panic_text("HashMap::inc_at: length must be non-negative");
        }
        if m.is_null() || seq.is_null() || len == 0 {
            return 0;
        }
        // Generated code only calls this helper with a compiler-typed String,
        // so borrow its bytes through the typed fast path. That keeps the
        // defensive registry check on general C ABI helpers while avoiding a
        // global lock for each k-mer window.
        crate::c_abi::ledger::map_str_probe();
        // SAFETY: `seq` is a String argument from compiled code, null or a live string body for the whole call.
        let seq_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(seq) };
        let (start_u, len_u) = (start as usize, len as usize);
        let end_u = match start_u.checked_add(len_u) {
            Some(end) if end <= seq_bytes.len() => end,
            _ => return 0,
        };
        let key_slice = &seq_bytes[start_u..end_u];
        if std::str::from_utf8(key_slice).is_err() {
            return 0;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::StrI64(Table::for_order(map.byte_order()));
        }
        let MapStorage::StrI64(inner) = &mut *storage else {
            return 0;
        };
        // Lookup is by `&[u8]` - `Vec<u8>: Borrow<[u8]>` lets the
        // hashbrown table hash the slice without first allocating an
        // owned key. Only the first occurrence of each unique k-mer
        // pays the `to_vec()` cost.
        let first = counter_sum(0, by, i64::MIN, i64::MAX);
        let mut fresh = false;
        let v = inner.get_or_insert_ref_with(
            ByteKeyRef::new(key_slice),
            || {
                crate::c_abi::ledger::map_str_key_copy(key_slice.len());
                map.len_cache.add(1);
                crate::c_abi::string::boxed_bytes(key_slice).into()
            },
            || {
                fresh = true;
                first
            },
        );
        bump_counter(v, fresh, by, i64::MIN, i64::MAX)
    })
}

/// `m.inc(key, by)` for `HashMap<String, i64>` - adds `by`
/// (default 1 in user code) to the value at `key`, inserting
/// the entry if absent. Halves the lock + hash work compared to
/// `m.insert(k, m.get_or(k, 0) + by)` and avoids the
/// double-borrow that pattern triggers in compiled mode.
unsafe fn map_inc_str_i64_impl(
    m: *mut GosMap,
    key: *const c_char,
    by: i64,
    lo: i64,
    hi: i64,
) -> i64 {
    if m.is_null() || key.is_null() {
        return 0;
    }
    // SAFETY: this `unsafe fn`'s caller passes `key` live; non-null, checked above.
    let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
    // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
    // `Map` not otherwise accessed during the call.
    let map = unsafe { &*m };
    if (lo, hi) == (i64::MIN, i64::MAX) {
        map_inc_str_bytes(map, key_bytes, by)
    } else {
        map_inc_str_bytes_within(map, key_bytes, by, lo, hi)
    }
}

/// `map.inc(key, by)` on a `Map<String, i64>` whose key arrives as bytes; an
/// owned key is made only when the key is new.
fn map_inc_str_bytes(map: &GosMap, key_bytes: &[u8], by: i64) -> i64 {
    map_inc_str_bytes_by(map, key_bytes, by, |count, by| {
        counter_sum(count, by, i64::MIN, i64::MAX)
    })
}

/// [`map_inc_str_bytes`] for counters of a value type spanning `lo..=hi`.
fn map_inc_str_bytes_within(map: &GosMap, key_bytes: &[u8], by: i64, lo: i64, hi: i64) -> i64 {
    map_inc_str_bytes_by(map, key_bytes, by, |count, by| {
        counter_sum(count, by, lo, hi)
    })
}

/// The one-probe counter both string-keyed forms share, adding with `add`.
#[inline]
fn map_inc_str_bytes_by(
    map: &GosMap,
    key_bytes: &[u8],
    by: i64,
    add: impl Fn(i64, i64) -> i64,
) -> i64 {
    crate::c_abi::ledger::map_str_probe();
    let mut storage = map.storage.lock();
    if matches!(*storage, MapStorage::Empty) {
        *storage = MapStorage::StrI64(Table::for_order(map.byte_order()));
    }
    let MapStorage::StrI64(inner) = &mut *storage else {
        return 0;
    };
    // A new key's first count is checked before its entry joins the table
    // and the length, so a panic leaves both as they were.
    let mut fresh = false;
    let v = inner.get_or_insert_ref_with(
        ByteKeyRef::new(key_bytes),
        || {
            crate::c_abi::ledger::map_str_key_copy(key_bytes.len());
            crate::c_abi::string::boxed_bytes(key_bytes).into()
        },
        || {
            let first = add(0, by);
            map.len_cache.add(1);
            fresh = true;
            first
        },
    );
    if !fresh {
        *v = add(*v, by);
    }
    *v
}

/// The key `s.substring(start, end)` names, trimmed when `trim` is set, read
/// in place: the same bytes the substring, and its `trim()`, would hold.
///
/// # Safety
///
/// `s` is a live, non-null Gossamer string body.
unsafe fn substring_key<'a>(s: *const c_char, start: i64, end: i64, trim: bool) -> &'a [u8] {
    // SAFETY: this `unsafe fn`'s caller passes `s` a live string body.
    let bytes = unsafe { crate::c_abi::string::substring_bytes(s, start, end) };
    if !trim {
        return bytes;
    }
    // A substring is cut on character boundaries, so the piece of a string
    // known to be UTF-8 is UTF-8 too.
    // SAFETY: this `unsafe fn`'s caller passes `s` a live string body.
    let text = if unsafe { crate::c_abi::string::typed_str_known_utf8(s) } {
        // SAFETY: `bytes` is a whole-character piece of UTF-8 text.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    } else {
        std::str::from_utf8(bytes).unwrap_or("")
    };
    text.trim().as_bytes()
}

/// `m.inc(s.substring(start, end), by)`, or of its `trim()` when `trim` is
/// nonzero, without building the substring.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_inc_substring_str_i64(
    m: *mut GosMap,
    s: *const c_char,
    start: i64,
    end: i64,
    trim: i64,
    by: i64,
) -> i64 {
    ffi_entry_passthrough!({
        if m.is_null() {
            return 0;
        }
        let key: &[u8] = if s.is_null() {
            b""
        } else {
            // SAFETY: `s` is a String argument from compiled code, live for the whole call.
            unsafe { substring_key(s, start, end, trim != 0) }
        };
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the
        // whole call.
        map_inc_str_bytes(unsafe { &*m }, key, by)
    })
}

/// The key a fused substring probe names: `s.substring(start, end)`, or its
/// `trim()` when `trim` is set, read in place out of `s`.
///
/// # Safety
/// `s` is null or a live string body that outlives the answer.
unsafe fn fused_substring_key<'a>(s: *const c_char, start: i64, end: i64, trim: i64) -> &'a [u8] {
    if s.is_null() {
        return b"";
    }
    // SAFETY: `s` is a live string body (contract).
    unsafe { substring_key(s, start, end, trim != 0) }
}

/// `get` on a `Map<String, _>` keyed by `s.substring(start, end)` (trimmed
/// when `trim` is set), without building the key.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_opt_substring_str(
    m: *const GosMap,
    s: *const c_char,
    start: i64,
    end: i64,
    trim: i64,
) -> i128 {
    ffi_entry!({
        if m.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is null or a live string body (C-ABI contract).
        let key = unsafe { fused_substring_key(s, start, end, trim) };
        // SAFETY: `m` is non-null (checked above) and live for the call (C-ABI contract).
        unsafe { map_get_str_opt_bytes(&*m, key) }
    })
}

/// `contains_key` on a `Map<String, _>` keyed by `s.substring(start, end)`
/// (trimmed when `trim` is set), without building the key.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_contains_substring_str(
    m: *const GosMap,
    s: *const c_char,
    start: i64,
    end: i64,
    trim: i64,
) -> bool {
    ffi_entry!({
        if m.is_null() {
            return false;
        }
        // SAFETY: `s` is null or a live string body (C-ABI contract).
        let key = unsafe { fused_substring_key(s, start, end, trim) };
        // SAFETY: `m` is non-null (checked above) and live for the call (C-ABI contract).
        map_contains_key_str_bytes(unsafe { &*m }, key)
    })
}

/// `get_or` on a `Map<String, V>` with a word value, keyed by
/// `s.substring(start, end)` (trimmed when `trim` is set), without building
/// the key.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_or_substring_str_i64(
    m: *const GosMap,
    s: *const c_char,
    start: i64,
    end: i64,
    trim: i64,
    default: i64,
) -> i64 {
    ffi_entry!({
        if m.is_null() {
            return default;
        }
        // SAFETY: `s` is null or a live string body (C-ABI contract).
        let key = unsafe { fused_substring_key(s, start, end, trim) };
        // SAFETY: `m` is non-null (checked above) and live for the call (C-ABI contract).
        map_get_or_str_i64_bytes(unsafe { &*m }, key, default)
    })
}

/// `or_insert` on a `Map<String, V>` whose value is a scalar owning nothing,
/// keyed by `s.substring(start, end)` (trimmed when `trim` is set): the key
/// is copied into the map only when it is absent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_or_insert_substring_str_i64(
    m: *mut GosMap,
    s: *const c_char,
    start: i64,
    end: i64,
    trim: i64,
    default: i64,
) -> i64 {
    ffi_entry!({
        if m.is_null() {
            return default;
        }
        // SAFETY: `s` is null or a live string body (C-ABI contract).
        let key = unsafe { fused_substring_key(s, start, end, trim) };
        // SAFETY: `m` is non-null (checked above) and live for the call, not otherwise accessed
        // (C-ABI contract).
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::StrI64(Table::for_order(map.byte_order()));
        }
        let MapStorage::StrI64(inner) = &mut *storage else {
            return default;
        };
        if let Some(v) = inner.get(ByteKeyRef::new(key)).copied() {
            return v;
        }
        inner.insert(crate::c_abi::string::boxed_bytes(key).into(), default);
        map.len_cache.add(1);
        default
    })
}

/// `for word in s.split_whitespace() { m.inc(word, by) }` without building
/// the words: each whitespace-separated piece is counted in place.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_inc_fields_str_i64(
    m: *mut GosMap,
    s: *const c_char,
    by: i64,
) {
    ffi_entry_passthrough!({
        if m.is_null() || s.is_null() {
            return;
        }
        // Read as `split_whitespace` reads its receiver, so the pieces are the same.
        // SAFETY: `s` is a String argument from compiled code, live for the whole call.
        let text = unsafe { crate::c_abi::gos_str_arg_text(s) };
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the
        // whole call.
        let map = unsafe { &*m };
        crate::c_abi::strings::for_each_whitespace_field(text, |word| {
            map_inc_str_bytes(map, word, by);
        });
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_inc_str_i64(
    m: *mut GosMap,
    key: *const c_char,
    by: i64,
) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract),
        // which the implementation accepts.
        unsafe { map_inc_str_i64_impl(m, key, by, i64::MIN, i64::MAX) }
    })
}

/// `m.inc(key, by)` on a `Map<String, _>` of integer counters spanning
/// `lo..=hi`, the bounds of the value type.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_inc_typed_str_i64(
    m: *mut GosMap,
    key: *const c_char,
    by: i64,
    lo: i64,
    hi: i64,
) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract),
        // which the implementation accepts.
        unsafe { map_inc_str_i64_impl(m, key, by, lo, hi) }
    })
}

/// `m.or_insert(key, default)` - inserts `default` for `key` only when
/// the key is absent; returns the current (possibly just-inserted) value.
/// `HashMap<String, i64>` variant.
unsafe fn map_or_insert_str_i64_impl(
    m: *mut GosMap,
    key: *const c_char,
    default: i64,
    typed_key: bool,
) -> i64 {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return default;
        }
        // SAFETY: this `unsafe fn`'s caller passes `key` live; non-null, checked above.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map` not otherwise accessed during the call.
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::StrI64(Table::for_order(map.byte_order()));
        }
        // A string-valued map stores its values as bytes, not as the word
        // every other value kind is stored as, so it answers through its own
        // entry: the caller's `default` is a `String` pointer whose bytes the
        // map copies, and the result is a fresh `String` holding the stored
        // text - the same shape `get_or` hands back.
        if let MapStorage::StrStr(inner) = &mut *storage {
            let default_bytes: &[u8] = if default == 0 {
                b""
            } else {
                // SAFETY: a non-zero default of a `String`-valued map is a live string body
                // (C-ABI contract).
                unsafe { crate::c_abi::gos_str_arg_bytes(default as usize as *const c_char) }
            };
            let stored = if let Some(v) = inner.get(ByteKeyRef::new(key_bytes)) {
                alloc_cstring(v)
            } else {
                let value = crate::c_abi::string::boxed_bytes(default_bytes);
                inner.insert(crate::c_abi::string::boxed_bytes(key_bytes).into(), value);
                map.len_cache.add(1);
                alloc_cstring(default_bytes)
            };
            drop(storage);
            if typed_key {
                // SAFETY: `key` arrived as a consuming-call argument, so this call owns the share
                // it releases (C-ABI contract).
                unsafe { crate::c_abi::string::consume_moved_string_typed(key.cast_mut()) };
            } else {
                // SAFETY: `key` arrived as a consuming-call argument, so this call owns the share
                // it releases (C-ABI contract).
                unsafe { crate::c_abi::string::consume_moved_string(key.cast_mut()) };
            }
            if default != 0 {
                // SAFETY: a non-zero `default` arrived as a consuming-call argument, so this call
                // owns the share it releases (C-ABI contract).
                unsafe {
                    crate::c_abi::string::consume_moved_string_typed(
                        default as usize as *mut c_char,
                    );
                }
            }
            return stored as usize as i64;
        }
        let MapStorage::StrI64(inner) = &mut *storage else {
            return default;
        };
        // A table value arrives as the caller's own, which the caller frees:
        // the entry keeps a copy of it and never releases it.
        let copies = owner_copies_on_share(map_value_owner(map));
        if let Some(v) = inner.get(ByteKeyRef::new(key_bytes)).copied() {
            // Key present: hand back the stored value. For a copy-blob
            // value (Vec / struct handle) the result remains an interior
            // borrow, just like Rust's `&mut V`; the caller must not own or
            // release it. The unused `default` value did receive the normal
            // container-call retain before this runtime helper ran, so drop
            // that prospective map share and leave its source owner for its
            // ordinary scope cleanup.
            if map_has_owned_values(map) && !copies && default != v {
                // SAFETY: `default` is a value the map held a share of, which it gives back here.
                unsafe { release_owned_value(map, default) };
            }
            // The key was retained as a consuming-call argument and copied
            // into the map's owned byte key, so release its source share.
            if typed_key {
                // SAFETY: `key` arrived as a consuming-call argument, so this call owns the share
                // it releases (C-ABI contract).
                unsafe { crate::c_abi::string::consume_moved_string_typed(key.cast_mut()) };
            } else {
                // SAFETY: `key` arrived as a consuming-call argument, so this call owns the share
                // it releases (C-ABI contract).
                unsafe { crate::c_abi::string::consume_moved_string(key.cast_mut()) };
            }
            return v;
        }
        // Key absent: the compiler's consuming-call retain supplies the
        // map's independent value share. The return below is a borrow of
        // that stored value and therefore does not create another share.
        let stored = if copies {
            // SAFETY: `default` is a value of the map's value class; this takes the map's own
            // share of it.
            unsafe { share_owned_value(map, default) }
        } else {
            default
        };
        inner.insert(crate::c_abi::string::boxed_bytes(key_bytes).into(), stored);
        map.len_cache.add(1);
        if typed_key {
            // SAFETY: `key` arrived as a consuming-call argument, so this call owns the share it
            // releases (C-ABI contract).
            unsafe { crate::c_abi::string::consume_moved_string_typed(key.cast_mut()) };
        } else {
            // SAFETY: `key` arrived as a consuming-call argument, so this call owns the share it
            // releases (C-ABI contract).
            unsafe { crate::c_abi::string::consume_moved_string(key.cast_mut()) };
        }
        stored
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_or_insert_str_i64(
    m: *mut GosMap,
    key: *const c_char,
    default: i64,
) -> i64 {
    // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract), which
    // the implementation accepts.
    unsafe { map_or_insert_str_i64_impl(m, key, default, false) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_or_insert_typed_str_i64(
    m: *mut GosMap,
    key: *const c_char,
    default: i64,
) -> i64 {
    // SAFETY: `m` and `key` are this shim's arguments, each null or live (C-ABI contract), which
    // the implementation accepts.
    unsafe { map_or_insert_str_i64_impl(m, key, default, true) }
}

/// `m.or_insert(key, default)` - `HashMap<i64, i64>` variant.
/// `or_insert` on an i64-keyed, `String`-valued map: the stored string, as a
/// share of its own the caller frees. The default arrives as a moved share.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_or_insert_i64_str(
    m: *mut GosMap,
    key: i64,
    default: *mut c_char,
) -> *mut c_char {
    // SAFETY: the caller passes `m` null or live, and `default` a moved share
    // (C-ABI contract), which the word entry takes over.
    unsafe {
        or_insert_owned_str(m, false, |m| {
            gos_rt_map_or_insert_i64_i64(m, key, default as i64)
        })
    }
}

/// `or_insert` on a `String`-keyed, `String`-valued map whose key the compiler
/// typed: the stored string, as a share of its own the caller frees. The key
/// and the default arrive as moved shares.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_or_insert_typed_str_str(
    m: *mut GosMap,
    key: *const c_char,
    default: *mut c_char,
) -> *mut c_char {
    // SAFETY: the caller passes `m` null or live, and `key` and `default` as
    // moved shares (C-ABI contract), which the word entry takes over.
    unsafe {
        or_insert_owned_str(m, true, |m| {
            gos_rt_map_or_insert_typed_str_i64(m, key, default as i64)
        })
    }
}

/// Runs the word `or_insert` entry `insert` on a `String`-valued map and
/// answers an owned string either way the map stores its values: string
/// storage answers a fresh copy of the stored bytes, and word storage the
/// stored string itself, which takes a share for the caller here. An empty
/// map starts as string storage.
unsafe fn or_insert_owned_str(
    m: *mut GosMap,
    str_key: bool,
    insert: impl FnOnce(*mut GosMap) -> i64,
) -> *mut c_char {
    let word_storage = if m.is_null() {
        false
    } else {
        // SAFETY: `m` is non-null and live for the whole call (caller contract).
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = if str_key {
                MapStorage::StrStr(Table::for_order(map.byte_order()))
            } else {
                MapStorage::I64Str(Table::for_order(map.word_order()))
            };
        }
        matches!(*storage, MapStorage::I64I64(_) | MapStorage::StrI64(_))
    };
    let answer = insert(m);
    if word_storage {
        // SAFETY: a word-stored value of a `String`-valued map is a live string.
        unsafe { crate::c_abi::string::gos_rt_str_retain_typed(answer as usize as *const c_char) };
    }
    answer as usize as *mut c_char
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_or_insert_i64_i64(
    m: *mut GosMap,
    key: i64,
    default: i64,
) -> i64 {
    ffi_entry!({
        if m.is_null() {
            return default;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::I64I64(Table::for_order(map.word_order()));
        }
        // See `map_or_insert_str_i64_impl`: a string-valued map stores bytes
        // rather than the value word, so it answers through its own entry.
        if let MapStorage::I64Str(inner) = &mut *storage {
            let default_bytes: &[u8] = if default == 0 {
                b""
            } else {
                // SAFETY: a non-zero default of a `String`-valued map is a live string body
                // (C-ABI contract).
                unsafe { crate::c_abi::gos_str_arg_bytes(default as usize as *const c_char) }
            };
            let stored = if let Some(v) = inner.get(&key) {
                alloc_cstring(v)
            } else {
                inner.insert(key, crate::c_abi::string::boxed_bytes(default_bytes));
                map.len_cache.add(1);
                alloc_cstring(default_bytes)
            };
            drop(storage);
            if default != 0 {
                // SAFETY: a non-zero `default` arrived as a consuming-call argument, so this call
                // owns the share it releases (C-ABI contract).
                unsafe {
                    crate::c_abi::string::consume_moved_string_typed(
                        default as usize as *mut c_char,
                    );
                }
            }
            return stored as usize as i64;
        }
        let MapStorage::I64I64(inner) = &mut *storage else {
            return default;
        };
        // A table value arrives as the caller's own, which the caller frees:
        // the entry keeps a copy of it and never releases it.
        let copies = owner_copies_on_share(map_value_owner(map));
        if let Some(v) = inner.get(&key).copied() {
            // The default arrived as a moved share the entry does not keep.
            if default != v && !copies && map_has_owned_values(map) {
                // SAFETY: `default` is a value the map held a share of, which it gives back here.
                unsafe { release_owned_value(map, default) };
            }
            return v;
        }
        let stored = if copies {
            // SAFETY: `default` is a value of the map's value class; this takes the map's own
            // share of it.
            unsafe { share_owned_value(map, default) }
        } else {
            default
        };
        inner.insert(key, stored);
        map.len_cache.add(1);
        stored
    })
}

/// `m.insert(k: i64, v: String)` - `HashMap<i64, String>` insert.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_i64_str(m: *mut GosMap, key: i64, val: *const c_char) {
    ffi_entry!({
        if m.is_null() || val.is_null() {
            return;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        // SAFETY: `val` is a String argument from compiled code, null or a live string body for the whole call.
        let val_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(val) };
        let mut storage = map.storage.lock();
        if matches!(*storage, MapStorage::Empty) {
            *storage = MapStorage::I64Str(Table::for_order(map.word_order()));
        }
        let MapStorage::I64Str(inner) = &mut *storage else {
            return;
        };
        if inner
            .insert(key, crate::c_abi::string::boxed_bytes(val_bytes))
            .is_none()
        {
            map.len_cache.add(1);
        }
        drop(storage);
        // Consuming insert copied the value bytes; release the moved-in gos-string.
        // SAFETY: `val` arrived as a consuming-call argument, so this call owns the share it
        // releases (C-ABI contract).
        unsafe { crate::c_abi::string::consume_moved_string(val.cast_mut()) };
    });
}

/// `m.get(k: i64) -> String` - returns an empty string when absent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_i64_str(m: *const GosMap, key: i64) -> *mut c_char {
    ffi_entry!({
        if m.is_null() {
            return empty_cstring();
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        let MapStorage::I64Str(inner) = &*storage else {
            return empty_cstring();
        };
        match inner.get(&key) {
            Some(v) => alloc_cstring(v),
            None => empty_cstring(),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_clear(m: *mut GosMap) {
    ffi_entry!({
        if m.is_null() {
            return;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        // A map a `MutexCell` update writes keeps its table, so the journal can
        // put every entry back; it records them all first.
        let journaled = journal::active() && {
            let own: &MapStorage = &mut storage;
            journal::covers(own)
        };
        if journaled {
            journal::record_all(&storage);
        }
        // A table this map shares with its copies is theirs too: the map gives
        // up its reference and starts empty, and the values go with the last reference.
        if !journaled && storage.table().shared.is_some() {
            storage.unpin();
            let owner = map_value_owner(map);
            let mut old = std::mem::replace(storage.table(), MapTable::own(MapStorage::Empty));
            drop(storage);
            // SAFETY: `old` is the reference this map held, of values of class `owner`.
            unsafe { old.release_entries(owner) };
            map.len_cache.set(0);
            return;
        }
        if map_has_owned_values(map) {
            match &*storage {
                MapStorage::I64I64(inner) => {
                    for &v in inner.values() {
                        // SAFETY: `v` is a value the map held a share of, which it gives back
                        // here.
                        unsafe { release_owned_value(map, v) };
                    }
                }
                MapStorage::StrI64(inner) => {
                    for &v in inner.values() {
                        // SAFETY: `v` is a value the map held a share of, which it gives back
                        // here.
                        unsafe { release_owned_value(map, v) };
                    }
                }
                MapStorage::SkeyVal { entries, .. } => {
                    for &v in entries.values() {
                        // SAFETY: `v` is a value the map held a share of, which it gives back
                        // here.
                        unsafe { release_owned_value(map, v) };
                    }
                }
                MapStorage::EkeyVal { entries } => {
                    for entry in entries.values() {
                        // SAFETY: `entry.value` is a value the map held a share of, which it
                        // gives back here.
                        unsafe { release_owned_value(map, entry.value) };
                    }
                }
                _ => {}
            }
        }
        // An enum-keyed map owns a share of every key node it stored,
        // independently of whether its values are owned.
        if let MapStorage::EkeyVal { entries } = &*storage {
            for entry in entries.values() {
                // SAFETY: every entry of an enum-keyed map holds a share of its key node, which
                // clearing gives back.
                unsafe { crate::c_abi::rc::gos_rt_rc_release(entry.key_node) };
            }
        }
        if journaled {
            storage.empty_keeping_kind();
        } else {
            *storage = MapStorage::Empty;
        }
        map.len_cache.set(0);
    });
}

/// Renders a `HashMap` to `{k: v, k2: v2}`, sorting entries by key so
/// the output is deterministic and byte-identical across tiers (an
/// `FxHashMap`'s bucket order is neither stable nor the same as the
/// VM's). Keys and values render the way the VM's `Display` does -
/// integers via `format_int`; string keys are quoted while string values
/// remain bare. Empty maps and storage
/// shapes whose values aren't scalar (struct-keyed / byte-erased)
/// render as `{}`; the codegen only routes scalar-keyed, scalar- or
/// string-valued maps here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_format(m: *const GosMap) -> *mut c_char {
    // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
    // formatter accepts.
    unsafe { gos_rt_map_format_tagged(m, 0, 0, std::ptr::null(), 0) }
}

/// Renders one map value word. An aggregate tag reads the word as the address
/// of the value's slot buffer: `9` renders it through the derived `fmt` in
/// `aux`, and `8` through the `aux_n` tuple tags `aux` addresses.
unsafe fn render_map_value(out: &mut String, word: i64, val_tag: i64, aux: *const u8, aux_n: i64) {
    if aux.is_null() {
        // SAFETY: `word` is a value of the kind `val_tag` names.
        unsafe { render_tagged_word(out, word, val_tag as u8) };
        return;
    }
    if val_tag == i64::from(gossamer_abi::DEBUG_PAYLOAD_ADT) {
        let slots: *const u8 = std::ptr::with_exposed_provenance(word as usize);
        // SAFETY: `slots` is the aggregate value and `aux` its formatter.
        out.push_str(&unsafe { crate::c_abi::result::adt_fmt_string(slots, aux.cast()) });
        return;
    }
    if val_tag == i64::from(TUPLE_TAG_NESTED) {
        let slots: *const i64 = std::ptr::with_exposed_provenance(word as usize);
        let mut slot_cursor = 0usize;
        let mut tag_cursor = 0usize;
        // SAFETY: `slots` holds the tuple value, laid out as `aux` describes.
        unsafe {
            render_tuple_elements(
                out,
                slots,
                DescStream::bare(aux),
                aux_n as usize,
                &mut slot_cursor,
                &mut tag_cursor,
            );
        }
        return;
    }
    // SAFETY: `word` is a value of the kind `val_tag` names.
    unsafe { render_tagged_word(out, word, val_tag as u8) };
}

/// Renders a `GosMap` whose keys and values are described by the descriptors
/// at `key_desc` and `val_desc` inside `tags`, so a nested container value
/// renders through the same walk rather than needing its own entry point.
///
/// # Safety
/// `m` is a live `GosMap`, and `tags` addresses descriptors at both offsets.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_format_desc(
    m: *const GosMap,
    tags: *const u8,
    key_desc: i64,
    val_desc: i64,
) -> *mut c_char {
    ffi_entry_passthrough!({
        if m.is_null() || tags.is_null() {
            return alloc_cstring(b"{}");
        }
        // SAFETY: `tags` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        let tags = unsafe { DescStream::new(tags) };
        // SAFETY: `m`, `tags` are this shim's arguments, live for the call (C-ABI contract);
        // non-null, checked above.
        unsafe { map_format_desc_stream(m, tags, key_desc as usize, val_desc as usize) }
    })
}

/// [`gos_rt_map_format_desc`] over an already-parsed stream, so the recursive
/// walk reaches a nested map without re-reading the stream header.
pub(crate) unsafe fn map_format_desc_stream(
    m: *const GosMap,
    tags: DescStream,
    key_desc: usize,
    val_desc: usize,
) -> *mut c_char {
    if m.is_null() {
        return alloc_cstring(b"{}");
    }
    {
        // SAFETY: `m` is non-null, checked above, and live by this `unsafe fn`'s contract.
        let aggregate = unsafe { map_aggregate_entries(m) };
        if !aggregate.is_empty() {
            let mut out = String::from("{");
            for (index, entry) in aggregate.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                let mut c = key_desc;
                let storage = if entry.key_by_word {
                    Storage::ByWord
                } else {
                    Storage::Inline
                };
                // SAFETY: each key is laid out as `key_desc` describes.
                unsafe {
                    render_desc_storage(
                        &mut out,
                        entry.key_slots.as_ptr().cast::<u8>(),
                        tags,
                        &mut c,
                        storage,
                    );
                }
                out.push_str(": ");
                let value = entry.value;
                let mut c = val_desc;
                // SAFETY: each value is laid out as `val_desc` describes.
                unsafe {
                    render_desc_storage(
                        &mut out,
                        std::ptr::from_ref(&value).cast::<u8>(),
                        tags,
                        &mut c,
                        Storage::ByWord,
                    );
                }
                entry.release();
            }
            out.push('}');
            return alloc_cstring(out.as_bytes());
        }
        // A key descriptor naming the unsigned tag orders its keys unsigned.
        let unsigned_keys = tags.byte(key_desc) == 1;
        // SAFETY: `m` is non-null, checked above, and live by this `unsafe fn`'s contract.
        let entries = unsafe { map_word_entries(m, unsigned_keys) };
        let mut out = String::from("{");
        let mut first = true;
        for (string_key, key, value) in entries {
            if first {
                first = false;
            } else {
                out.push_str(", ");
            }
            if let Some(bytes) = string_key {
                out.push_str(&format!("{:?}", String::from_utf8_lossy(&bytes)));
            } else {
                let mut c = key_desc;
                let slot = std::ptr::from_ref(&key).cast::<u8>();
                // SAFETY: `slot` addresses the key word, laid out as `key_desc` describes.
                unsafe { render_desc_value(&mut out, slot, tags, &mut c) };
            }
            out.push_str(": ");
            let word = match value {
                EntryValue::Text(bytes) => {
                    out.push_str(&format!("{:?}", String::from_utf8_lossy(&bytes)));
                    continue;
                }
                EntryValue::Word(word) => word,
            };
            let mut c = val_desc;
            let slot = std::ptr::from_ref(&word).cast::<u8>();
            // SAFETY: `slot` addresses the value word, laid out as `val_desc` describes.
            unsafe { render_desc_storage(&mut out, slot, tags, &mut c, Storage::ByWord) };
        }
        out.push('}');
        alloc_cstring(out.as_bytes())
    }
}

/// A map entry's value as its storage keeps it: a word the value descriptor
/// reads, or the bytes of a `String`.
enum EntryValue {
    Word(i64),
    Text(Vec<u8>),
}

/// The bytes of a string key, the word of any other key, and the value.
type WordEntry = (Option<Vec<u8>>, i64, EntryValue);

/// The entries of a map keyed by a word or a string, in deterministic key
/// order - unsigned for a key declared `u64` / `usize`, signed for every other
/// integer key. A string key travels as its bytes, beside an unused key word.
/// A map keyed by an aggregate yields nothing: [`map_aggregate_entries`]
/// reads it.
unsafe fn map_word_entries(m: *const GosMap, unsigned_keys: bool) -> Vec<WordEntry> {
    // SAFETY: `m` is non-null (checked by the caller) and live (this `unsafe fn`'s caller).
    let map = unsafe { &*m };
    let storage = map.storage.read();
    let text = |bytes: &[u8]| EntryValue::Text(bytes.to_vec());
    let (mut out, ordered): (Vec<WordEntry>, bool) = match &*storage {
        MapStorage::I64I64(inner) => (
            inner
                .iter()
                .map(|(k, v)| (None, *k, EntryValue::Word(*v)))
                .collect(),
            inner.is_ordered(),
        ),
        MapStorage::I64Str(inner) => (
            inner
                .iter()
                .map(|(k, v)| (None, *k, text(v.as_ref())))
                .collect(),
            inner.is_ordered(),
        ),
        MapStorage::StrI64(inner) => (
            inner
                .iter()
                .map(|(k, v)| (Some(k.as_slice().to_vec()), 0, EntryValue::Word(*v)))
                .collect(),
            inner.is_ordered(),
        ),
        MapStorage::StrStr(inner) => (
            inner
                .iter()
                .map(|(k, v)| (Some(k.as_slice().to_vec()), 0, text(v.as_ref())))
                .collect(),
            inner.is_ordered(),
        ),
        MapStorage::Empty
        | MapStorage::Bytes(_)
        | MapStorage::SkeyVal { .. }
        | MapStorage::EkeyVal { .. } => return Vec::new(),
    };
    if !ordered {
        let order = if unsigned_keys {
            KeyOrder::Unsigned
        } else {
            KeyOrder::Signed
        };
        let order = order.for_map(map);
        out.sort_unstable_by(|a, b| (&a.0, order.rank(a.1)).cmp(&(&b.0, order.rank(b.1))));
    }
    out
}

/// One entry of a map keyed by an aggregate, for the descriptor walk: the
/// key's own slot buffer and the value word. A struct, tuple, or fixed array
/// key is stored content-encoded, so its slots are rebuilt from that encoding
/// exactly as `keys()` rebuilds them; an enum key is a single node word.
struct DescEntry {
    key_slots: Vec<i64>,
    /// True when the single key slot holds a word addressing the key - an
    /// enum node - rather than the key's own slots.
    key_by_word: bool,
    /// Slot indices holding a c-string this entry allocated while decoding,
    /// which the renderer releases once the entry is rendered.
    owned_strings: Vec<usize>,
    /// Slot indices holding a sequence this entry rebuilt while decoding,
    /// released the same way.
    owned_vecs: Vec<usize>,
    /// Slot indices holding a payload blob this entry rebuilt while decoding,
    /// released the same way.
    owned_blobs: Vec<usize>,
    value: i64,
}

impl DescEntry {
    fn release(&self) {
        for &index in &self.owned_blobs {
            let ptr: *mut u8 =
                std::ptr::with_exposed_provenance_mut(self.key_slots[index] as usize);
            if !ptr.is_null() {
                // SAFETY: `owned_blobs` names key slots holding blobs this snapshot rebuilt, whose
                // shares it owns.
                unsafe { crate::c_abi::rc::gos_rt_rc_release(ptr) };
            }
        }
        for &index in &self.owned_vecs {
            let ptr: *mut GosVec =
                std::ptr::with_exposed_provenance_mut(self.key_slots[index] as usize);
            if !ptr.is_null() {
                // SAFETY: `owned_vecs` names key slots holding `Vec`s this snapshot copied, whose
                // shares it owns.
                unsafe { gos_rt_vec_free(ptr) };
            }
        }
        for &index in &self.owned_strings {
            let ptr: *mut c_char =
                std::ptr::with_exposed_provenance_mut(self.key_slots[index] as usize);
            if !ptr.is_null() {
                // SAFETY: `owned_strings` names key slots holding strings this snapshot copied,
                // whose shares it owns.
                unsafe { crate::c_abi::string::gos_rt_str_free(ptr) };
            }
        }
    }
}

/// Every entry of an aggregate-keyed map, ordered by the stored key bytes so
/// rendering is stable across runs the way the bytecode tier's is.
unsafe fn map_aggregate_entries(m: *const GosMap) -> Vec<DescEntry> {
    // SAFETY: `m` is non-null (checked by the caller) and live (this `unsafe fn`'s caller).
    let map = unsafe { &*m };
    let storage = map.storage.read();
    match &*storage {
        MapStorage::SkeyVal { entries, desc } => {
            let slots = crate::c_abi::slot_key::desc_slots(desc).len();
            let mut keys: Vec<&ByteKey> = entries.keys().collect();
            if !entries.is_ordered() {
                keys.sort_by_cached_key(|key| skey_order(key.as_slice(), desc));
            }
            keys.into_iter()
                .filter_map(|k| {
                    // A field-less key owns no slots, yet the renderer reads
                    // through the buffer's address, so it always points at
                    // storage of its own.
                    let mut key_slots = vec![0i64; slots.max(1)];
                    // A user-ordered map keys by the slots themselves, which
                    // the map owns and the reader only looks at.
                    if entries.keys_own_slots() {
                        for (index, slot) in key_slots.iter_mut().enumerate() {
                            *slot = k
                                .as_slice()
                                .get(index * 8..index * 8 + 8)
                                .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
                                .map_or(0, i64::from_le_bytes);
                        }
                        return Some(DescEntry {
                            key_slots,
                            key_by_word: false,
                            owned_strings: Vec::new(),
                            owned_vecs: Vec::new(),
                            owned_blobs: Vec::new(),
                            value: entries[k],
                        });
                    }
                    if !decode_skey_into(k.as_slice(), desc, &mut key_slots) {
                        return None;
                    }
                    let owned = crate::c_abi::slot_key::owned_slots(desc);
                    let slots_of = |wanted: &[u8]| -> Vec<usize> {
                        owned
                            .iter()
                            .filter(|slot| {
                                wanted.contains(&slot.letter)
                                    && slot.is_live(|index| key_slots[index])
                            })
                            .map(|slot| slot.word)
                            .collect()
                    };
                    let (owned_strings, owned_vecs, owned_blobs) =
                        (slots_of(b"S"), slots_of(b"VUFE"), slots_of(b"BN"));
                    Some(DescEntry {
                        key_slots,
                        key_by_word: false,
                        owned_strings,
                        owned_vecs,
                        owned_blobs,
                        value: entries[k],
                    })
                })
                .collect()
        }
        MapStorage::EkeyVal { entries } => {
            let mut keys: Vec<&ByteKey> = entries.keys().collect();
            if !entries.is_ordered() {
                keys.sort_unstable();
            }
            keys.into_iter()
                .map(|k| {
                    let entry = &entries[k];
                    DescEntry {
                        key_slots: vec![entry.key_node as usize as i64],
                        key_by_word: true,
                        owned_strings: Vec::new(),
                        owned_vecs: Vec::new(),
                        owned_blobs: Vec::new(),
                        value: entry.value,
                    }
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Renders a `GosMap` whose values carry `val_tag`, the tuple tag encoding:
/// a container tag reads the stored word as a handle rather than as the
/// integer it would otherwise print as. Tag `0` is the scalar rendering
/// [`gos_rt_map_format`] performs.
///
/// # Safety
/// `m` is a live `GosMap` whose value words match `val_tag`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_format_tagged(
    m: *const GosMap,
    key_tag: i64,
    val_tag: i64,
    aux: *const u8,
    aux_n: i64,
) -> *mut c_char {
    ffi_entry_passthrough!({
        if m.is_null() {
            return alloc_cstring(b"{}");
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        let entries = match &*storage {
            MapStorage::Empty => 0,
            MapStorage::I64I64(inner) => inner.len(),
            MapStorage::StrI64(inner) => inner.len(),
            MapStorage::StrStr(inner) => inner.len(),
            MapStorage::I64Str(inner) => inner.len(),
            MapStorage::Bytes(inner) => inner.len(),
            MapStorage::SkeyVal { entries, .. } => entries.len(),
            MapStorage::EkeyVal { entries } => entries.len(),
        };
        crate::c_abi::ledger::map_format(entries);
        let mut out = String::from("{");
        let push_entry = |out: &mut String, first: &mut bool, k: &str, v: &str| {
            if *first {
                *first = false;
            } else {
                out.push_str(", ");
            }
            out.push_str(k);
            out.push_str(": ");
            out.push_str(v);
        };
        let quote_key = |key: &[u8]| format!("{:?}", String::from_utf8_lossy(key));
        // An integer key follows the width its declaration named: `1` is the
        // unsigned tag, so a key at or above `i64::MAX` reads as its own
        // decimal rather than the negative the same bits spell.
        let format_key = |k: i64| {
            // The key's own tag decides how its word reads: an unsigned
            // decimal, a float's value rather than the bits' integer, a
            // `bool`, or a `char`.
            let mut out = String::new();
            // SAFETY: `k` is a key of the kind `key_tag` names.
            unsafe { render_tagged_word(&mut out, k, key_tag as u8) };
            out
        };
        // A key declared `u64` / `usize` orders unsigned and a float by its
        // value; every other scalar key orders as the signed word it is.
        let declared = if key_tag == 1 {
            KeyOrder::Unsigned
        } else {
            KeyOrder::Signed
        };
        let declared = declared.for_map(map);
        let key_order = |k: i64| declared.rank(k);
        let mut first = true;
        match &*storage {
            MapStorage::I64I64(inner) => {
                let mut entries: Vec<(i64, i64)> = inner.iter().map(|(k, v)| (*k, *v)).collect();
                if !inner.is_ordered() {
                    entries.sort_unstable_by_key(|(k, _)| key_order(*k));
                }
                for (k, v) in entries {
                    let mut value = String::new();
                    // SAFETY: `v` is a value of the kind `val_tag` names, and `aux` its formatter
                    // or descriptor.
                    unsafe { render_map_value(&mut value, v, val_tag, aux, aux_n) };
                    push_entry(&mut out, &mut first, &format_key(k), &value);
                }
            }
            MapStorage::StrI64(inner) => {
                let mut entries: Vec<(&[u8], i64)> =
                    inner.iter().map(|(k, v)| (k.as_slice(), *v)).collect();
                if !inner.is_ordered() {
                    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                }
                for (k, v) in entries {
                    let key = quote_key(k);
                    let mut value = String::new();
                    // SAFETY: `v` is a value of the kind `val_tag` names, and `aux` its formatter
                    // or descriptor.
                    unsafe { render_map_value(&mut value, v, val_tag, aux, aux_n) };
                    push_entry(&mut out, &mut first, &key, &value);
                }
            }
            MapStorage::StrStr(inner) => {
                let mut entries: Vec<(&[u8], &[u8])> = inner
                    .iter()
                    .map(|(k, v)| (k.as_slice(), v.as_ref()))
                    .collect();
                if !inner.is_ordered() {
                    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                }
                for (k, v) in entries {
                    let key = quote_key(k);
                    push_entry(&mut out, &mut first, &key, &quote_key(v));
                }
            }
            MapStorage::I64Str(inner) => {
                let mut entries: Vec<(i64, &[u8])> =
                    inner.iter().map(|(k, v)| (*k, v.as_ref())).collect();
                if !inner.is_ordered() {
                    entries.sort_unstable_by_key(|(k, _)| key_order(*k));
                }
                for (k, v) in entries {
                    push_entry(&mut out, &mut first, &format_key(k), &quote_key(v));
                }
            }
            MapStorage::Empty
            | MapStorage::Bytes(_)
            | MapStorage::SkeyVal { .. }
            | MapStorage::EkeyVal { .. } => {}
        }
        out.push('}');
        alloc_cstring(out.as_bytes())
    })
}

/// Drops a `HashMap` allocated by [`gos_rt_map_new`] /
/// [`gos_rt_map_new_with_capacity`]. The MIR's drop-insertion pass
/// emits a call to this at every function return for any local
/// that owns a freshly-constructed map and isn't moved into the
/// return slot. Idempotent on null.
///
///
/// # Safety
///
/// Only call this on a pointer returned by one of the
/// runtime's `gos_rt_map_new*` constructors - the runtime's
/// [`GosMap`] layout includes a `parking_lot::Mutex<...>` and
/// dropping a binding-side `BindingGosMap` (two parallel `GosVec`
/// pointers) here would `Box::from_raw` the wrong shape and run
/// `Mutex::drop` over garbage. Use [`gos_rt_binding_map_free`] for
/// the binding-shaped aggregate instead.
/// Marks `m` as holding RC copy-blob values. Emitted by the MIR lowering
/// immediately after construction. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_blob_values(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    unsafe { &*m }
        .value_owner
        .store(MAP_VALUE_RC, Ordering::Release);
}

/// Marks `m` as holding `String` values in word storage (a struct- or
/// enum-keyed map). Emitted by the MIR lowering immediately after
/// construction. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_str_values(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    unsafe { &*m }
        .value_owner
        .store(MAP_VALUE_STR, Ordering::Release);
}

/// Marks `m` as holding `Vec`/slice values. The map owns one Vec reference
/// per entry; this is distinct from a copy blob because Vecs have their own
/// refcount and destructor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_vec_values(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    unsafe { &*m }
        .value_owner
        .store(MAP_VALUE_VEC, Ordering::Release);
}

/// Marks `m` as holding `Map` values. A `GosMap` has no reference count, so
/// the map keeps a table of its own for each entry: an insert stores a copy,
/// a read lends the stored table, and overwrite, removal, and free release
/// the entry's table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_map_values(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    unsafe { &*m }
        .value_owner
        .store(MAP_VALUE_MAP, Ordering::Release);
}

/// Marks `m` as holding heap (`MinHeap` / `MaxHeap`) values. A heap is a
/// counted vector, so an entry holds a share of it and a copy of the map takes
/// a heap of its own; a read lends the stored heap, which a binding copies.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_heap_values(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    unsafe { &*m }
        .value_owner
        .store(MAP_VALUE_HEAP, Ordering::Release);
}

/// Marks `m` as holding `Deque`, `Queue`, or `Stack` values, owned entry by
/// entry as [`gos_rt_map_set_map_values`] owns `Map` values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_deque_values(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    unsafe { &*m }
        .value_owner
        .store(MAP_VALUE_DEQUE, Ordering::Release);
}

/// Marks `m` as holding `Weak` values: an entry keeps one weak share of its
/// value, a read hands out a weak share of its own, and overwrite, removal,
/// and free give the entry's share back.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_weak_values(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    unsafe { &*m }
        .value_owner
        .store(MAP_VALUE_WEAK, Ordering::Release);
}

/// Marks `m` as holding `json::Value` values: each entry has a separate handle,
/// freed when the entry is overwritten, removed, or dies with the map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_json_values(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    unsafe { &*m }
        .value_owner
        .store(MAP_VALUE_JSON, Ordering::Release);
}

/// Marks `m` as holding `Set` values, owned entry by entry as
/// [`gos_rt_map_set_map_values`] owns `Map` values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_set_values(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    unsafe { &*m }
        .value_owner
        .store(MAP_VALUE_SET, Ordering::Release);
}

fn map_value_owner(m: &GosMap) -> u8 {
    m.value_owner.load(Ordering::Acquire)
}

fn map_has_owned_values(m: &GosMap) -> bool {
    map_value_owner(m) != MAP_VALUE_NONE
}

/// Release one stored blob value word: a copy blob the map holds a share of.
unsafe fn release_blob_value(word: i64) {
    if word != 0 {
        // SAFETY: a non-zero blob value word is a live counted node.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(word as usize as *mut u8) };
    }
}

/// Retain one stored blob value word before handing it out.
unsafe fn retain_blob_value(word: i64) {
    if word != 0 {
        // SAFETY: a non-zero blob value word is a live counted node.
        unsafe { crate::c_abi::rc::gos_rt_rc_retain(word as usize as *mut u8) };
    }
}

unsafe fn release_owned_value(m: &GosMap, word: i64) {
    // SAFETY: `word` is a value of this map's value class, whose share the caller gives back.
    unsafe { release_owned_value_tag(map_value_owner(m), word) };
}

/// Same as [`release_owned_value`], keyed directly by a `value_owner` tag -
/// for storage that no longer sits under the `GosMap` whose tag it was
/// built with.
pub(crate) unsafe fn release_owned_value_tag(owner: u8, word: i64) {
    if word == 0 {
        return;
    }
    match owner {
        // SAFETY: a map of counted-node values holds a share of each value word.
        MAP_VALUE_RC => unsafe { release_blob_value(word) },
        // SAFETY: a map of `Weak` values holds a weak share of each value word.
        MAP_VALUE_WEAK => unsafe {
            crate::c_abi::rc::gos_rt_rc_weak_release(word as usize as *mut u8);
        },
        // SAFETY: a map of `Vec` values holds a share of each value word.
        MAP_VALUE_VEC | MAP_VALUE_HEAP => unsafe { gos_rt_vec_free(word as usize as *mut GosVec) },
        // SAFETY: a map of `Map` values owns each value word.
        MAP_VALUE_MAP => unsafe { gos_rt_map_free(word as usize as *mut GosMap) },
        // SAFETY: a map of `Set` values owns each value word.
        MAP_VALUE_SET => unsafe { gos_rt_set_free(word as usize as *mut GosSet) },
        // SAFETY: a map of deque values owns each value word.
        MAP_VALUE_DEQUE => unsafe {
            crate::c_abi::deque::gos_rt_deque_free(
                word as usize as *mut crate::c_abi::deque::GosDeque,
            );
        },
        // SAFETY: a map of `String` values holds a share of each value word.
        MAP_VALUE_STR => unsafe {
            crate::c_abi::string::gos_rt_str_free_typed(word as usize as *mut c_char);
        },
        // SAFETY: a map of `json::Value` values owns the handle in each value word.
        MAP_VALUE_JSON => unsafe {
            crate::c_abi::json::gos_rt_json_free(word as usize as *mut crate::c_abi::json::GosJson);
        },
        _ => {}
    }
}

/// Releases every share `storage` holds: each value under `owner`, and the
/// key node of every enum-keyed entry, which the map owns whether or not
/// its values are owned.
unsafe fn release_storage_entries(owner: u8, storage: &MapStorage) {
    // SAFETY: every word the storage holds is a value of the owner class `owner` names, whose
    // share the map holds.
    let release = |word: i64| unsafe { release_owned_value_tag(owner, word) };
    let values_owned = owner != MAP_VALUE_NONE;
    match storage {
        MapStorage::I64I64(inner) if values_owned => inner.values().for_each(|&v| release(v)),
        MapStorage::StrI64(inner) if values_owned => inner.values().for_each(|&v| release(v)),
        MapStorage::SkeyVal { entries, desc } => {
            if values_owned {
                entries.values().for_each(|&v| release(v));
            }
            if entries.keys_own_slots() {
                for key in entries.keys() {
                    // SAFETY: a user-ordered map's key holds a share of each
                    // word its slots name, which the map's death gives back.
                    unsafe {
                        crate::c_abi::slot_key::release_slots(key.as_slice(), Some(desc), false);
                    }
                }
            }
        }
        MapStorage::EkeyVal { entries } => {
            for entry in entries.values() {
                release(entry.value);
                // SAFETY: every entry of an enum-keyed map holds a share of its key node.
                unsafe { crate::c_abi::rc::gos_rt_rc_release(entry.key_node) };
            }
        }
        _ => {}
    }
}

/// `previous`, a read of the entry an insert is about to replace, as a value
/// the caller owns: a read lends a table or a heap as the entry stores it, and
/// the insert gives that stored one back, so the caller takes a share or a
/// copy of its own first. Every other value class is read as a share already.
///
/// # Safety
///
/// `m` is null or a live map, and `previous` a carrier a read of it answered.
unsafe fn owned_previous(m: *const GosMap, previous: i128) -> i128 {
    use crate::c_abi::result::{result_disc_of, result_payload_of};
    if m.is_null() || result_disc_of(previous) != 0 {
        return previous;
    }
    // SAFETY: `m` is non-null and live (caller contract).
    let owner = map_value_owner(unsafe { &*m });
    if !(owner_copies_on_share(owner) || matches!(owner, MAP_VALUE_HEAP | MAP_VALUE_JSON)) {
        return previous;
    }
    // SAFETY: a `Some` payload of a read of this map is a live value of its class.
    let own = unsafe { share_owned_value_tag(owner, result_payload_of(previous)) };
    gos_rt_result_new(0, own)
}

/// The value word a read hands out: a share of a counted value, which the
/// caller's carrier releases, or the stored table itself for a `Map` / `Set`
/// value - a carrier never owns a table, so the caller copies one it keeps.
unsafe fn lend_owned_value(m: &GosMap, word: i64) -> i64 {
    let owner = map_value_owner(m);
    if owner_copies_on_share(owner) || matches!(owner, MAP_VALUE_HEAP | MAP_VALUE_JSON) {
        return word;
    }
    // SAFETY: `word` is a value of the map's value class; this takes the map's own share of it.
    unsafe { share_owned_value(m, word) }
}

/// The word a new holder of `word` keeps: a share of a counted value, or a
/// copy of a table value.
unsafe fn share_owned_value(m: &GosMap, word: i64) -> i64 {
    // SAFETY: `word` is a value of this map's value class.
    unsafe { share_owned_value_tag(map_value_owner(m), word) }
}

/// Same as [`share_owned_value`], keyed directly by a `value_owner` tag
/// instead of a live `GosMap` - used while building a cloned map's storage,
/// before a `GosMap` wrapping it exists to read the tag from.
pub(crate) unsafe fn share_owned_value_tag(owner: u8, word: i64) -> i64 {
    if word == 0 {
        return word;
    }
    match owner {
        // SAFETY: a non-zero value word of a counted-node map is a live node.
        MAP_VALUE_RC => unsafe { retain_blob_value(word) },
        // SAFETY: a non-zero value word of a `Weak` map is a block its weak share keeps
        // allocated.
        MAP_VALUE_WEAK => unsafe {
            crate::c_abi::rc::gos_rt_rc_weak_retain(word as usize as *mut u8);
        },
        // SAFETY: a non-zero value word of a `Vec` map is a live `Vec`.
        MAP_VALUE_VEC | MAP_VALUE_HEAP => unsafe {
            crate::c_abi::gos_rt_vec_retain(word as usize as *mut GosVec);
        },
        MAP_VALUE_MAP => {
            // SAFETY: a non-zero value word of a `Map` map is a live `Map`.
            return unsafe { gos_rt_map_clone(word as usize as *const GosMap) } as i64;
        }
        MAP_VALUE_SET => {
            // SAFETY: a non-zero value word of a `Set` map is a live `Set`.
            return unsafe { crate::c_abi::set::gos_rt_set_clone(word as usize as *const GosSet) }
                as i64;
        }
        MAP_VALUE_DEQUE => {
            // SAFETY: a non-zero value word of a deque map is a live deque.
            let copy = unsafe {
                crate::c_abi::deque::gos_rt_deque_clone(
                    word as usize as *mut crate::c_abi::deque::GosDeque,
                )
            };
            return copy as i64;
        }
        // SAFETY: a non-zero value word of a `String` map is a live string.
        MAP_VALUE_STR => unsafe {
            crate::c_abi::string::gos_rt_str_retain_typed(word as usize as *const c_char);
        },
        MAP_VALUE_JSON => {
            // SAFETY: a non-zero value word of a `json::Value` map is a live handle.
            return unsafe {
                crate::c_abi::json::gos_rt_json_clone(
                    word as usize as *const crate::c_abi::json::GosJson,
                )
            } as i64;
        }
        _ => {}
    }
    word
}

/// The value word a cloned map stores for `word`. A `Vec` value is copied, as
/// `gos_rt_vec_clone` copies a `Vec` element: `push` and every other in-place
/// write reach a stored `Vec` without checking its count, so two maps may not
/// hold one. Every other owned value is shared.
unsafe fn adopt_cloned_value(owner: u8, word: i64) -> i64 {
    if word != 0 && matches!(owner, MAP_VALUE_VEC | MAP_VALUE_HEAP) {
        // SAFETY: a non-zero value word of a `Vec` map is a live `Vec`.
        return unsafe { crate::c_abi::gos_rt_vec_clone(word as usize as *const GosVec) } as i64;
    }
    // SAFETY: `word` is a value of the owner class `owner` names.
    unsafe { share_owned_value_tag(owner, word) }
}

/// Deep-clones `storage`'s entries into a fresh `MapStorage` of the same
/// shape, retaining any RC-managed value or key node the clone now shares
/// with the source (a byte-blob deep copy for everything else). Mirrors
/// [`gos_rt_map_mark_shared`]'s per-variant walk, but builds a new table
/// instead of flipping the source's atomics.
fn clone_map_storage(storage: &MapStorage, value_owner: u8) -> MapStorage {
    match storage {
        MapStorage::Empty => MapStorage::Empty,
        MapStorage::I64I64(m) => {
            let mut cloned = m.clone();
            if value_owner != MAP_VALUE_NONE {
                for v in cloned.values_mut() {
                    // SAFETY: each value is one the source map owns, of class `value_owner`.
                    *v = unsafe { adopt_cloned_value(value_owner, *v) };
                }
            }
            MapStorage::I64I64(cloned)
        }
        MapStorage::StrI64(m) => {
            let mut cloned = m.clone();
            if value_owner != MAP_VALUE_NONE {
                for v in cloned.values_mut() {
                    // SAFETY: each value is one the source map owns, of class `value_owner`.
                    *v = unsafe { adopt_cloned_value(value_owner, *v) };
                }
            }
            MapStorage::StrI64(cloned)
        }
        MapStorage::SkeyVal { entries, desc } => {
            let mut cloned = entries.clone();
            if value_owner != MAP_VALUE_NONE {
                for v in cloned.values_mut() {
                    // SAFETY: each value is one the source map owns, of class `value_owner`.
                    *v = unsafe { adopt_cloned_value(value_owner, *v) };
                }
            }
            if cloned.keys_own_slots() {
                for key in cloned.keys() {
                    // The copy names the same words the source's keys do, so
                    // it takes a share of each.
                    // SAFETY: the slots hold the words the descriptor names.
                    unsafe {
                        crate::c_abi::slot_key::retain_slots(key.as_slice(), Some(desc), false);
                    }
                }
            }
            MapStorage::SkeyVal {
                entries: cloned,
                desc: desc.clone(),
            }
        }
        MapStorage::StrStr(m) => MapStorage::StrStr(m.clone()),
        MapStorage::I64Str(m) => MapStorage::I64Str(m.clone()),
        MapStorage::Bytes(m) => MapStorage::Bytes(m.clone()),
        MapStorage::EkeyVal { entries } => {
            let mut cloned = entries.empty_like();
            for (k, e) in entries {
                if !e.key_node.is_null() {
                    // SAFETY: `key_node` is non-null (checked above) and a live node the source
                    // entry holds a share of.
                    unsafe { crate::c_abi::rc::gos_rt_rc_retain(e.key_node) };
                }
                cloned.insert(
                    k.clone(),
                    EnumEntry {
                        // SAFETY: the value is one the source map owns, of class `value_owner`.
                        value: unsafe { adopt_cloned_value(value_owner, e.value) },
                        key_node: e.key_node,
                    },
                );
            }
            MapStorage::EkeyVal { entries: cloned }
        }
    }
}

/// `xs.clone()` for a `Map` / `Set` receiver, and the primitive a `let`
/// binding or by-value call argument uses to give the binding an
/// independent table instead of aliasing the source. Allocates a fresh
/// `GosMap` with a deep copy of every entry, retaining any RC-managed
/// value or key node the copy now shares with the source.
///
/// `GosMap` carries no refcount of its own (unlike `GosVec` / strings,
/// which have an atomic strong count in their header) - every `HashMap` /
/// `Set` binding owns its table uniquely, so a plain pointer copy at a
/// `let` binding either double-frees the table once both bindings' drop
/// points run, or - if the drop pass elides one as a mere alias - leaves
/// both bindings mutating the same live table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_clone(src: *const GosMap) -> *mut GosMap {
    ffi_entry!({
        if src.is_null() {
            return gos_rt_map_new(8, 8);
        }
        // SAFETY: `src` is a handle from compiled code, checked non-null above and live for the whole call.
        let source = unsafe { &*src };
        let owner = map_value_owner(source);
        let shared = source.storage.lock().table().share(owner);
        crate::c_abi::ledger::map_inc();
        map_handle(GosMap {
            len_cache: MapLen::new(source.len_cache.get()),
            storage: BiasedLock::new(shared),
            value_owner: AtomicU8::new(owner),
            float_keys: std::sync::atomic::AtomicBool::new(
                source.float_keys.load(Ordering::Acquire),
            ),
            ordered: AtomicU8::new(source.ordered.load(Ordering::Acquire)),
            user_cmp: std::sync::atomic::AtomicUsize::new(source.user_cmp.load(Ordering::Acquire)),
            user_cmp_form: std::sync::atomic::AtomicU8::new(
                source.user_cmp_form.load(Ordering::Acquire),
            ),
            held_keys: std::sync::atomic::AtomicBool::new(source.held_keys.load(Ordering::Acquire)),
            extra_holders: AtomicU32::new(0),
        })
    })
}

/// `*dst = src` through a `&mut Map`: the table every holder of the
/// reference names keeps its identity and takes a copy of `src`'s entries,
/// releasing the ones it held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_assign(dst: *mut GosMap, src: *const GosMap) {
    ffi_entry!({
        if dst.is_null() || src.is_null() || std::ptr::addr_eq(dst.cast_const(), src) {
            return;
        }
        // SAFETY: `src` is a handle from compiled code, checked non-null above and live for the whole call.
        let source = unsafe { &*src };
        let owner = map_value_owner(source);
        let shared = source.storage.lock().table().share(owner);
        // SAFETY: `dst` is a handle from compiled code, checked non-null above and live for the whole call.
        let target = unsafe { &mut *dst };
        let old_owner = map_value_owner(target);
        let mut old = {
            let mut guard = target.storage.lock();
            guard.unpin();
            std::mem::replace(guard.table(), shared)
        };
        target.value_owner.store(owner, Ordering::Release);
        target.len_cache.set(source.len_cache.get());
        // SAFETY: `old` is the table this map held before the swap.
        unsafe { old.release_entries(old_owner) };
    });
}

/// Marks `m` shared across goroutines so every subsequent operation
/// takes the real lock instead of the goroutine-local fast path.
/// Codegen emits this at goroutine-spawn / channel-send escape points
/// for `HashMap`-typed values, on the owning goroutine *before* the map
/// is published - the same ordering `gos_rt_rc_mark_shared` relies on,
/// so the flip races with no concurrent reader. Aggregate (RC copy-blob)
/// values are marked shared too, since they become reachable from the
/// other goroutine through the now-shared map. Idempotent; null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_mark_shared(m: *mut GosMap) {
    ffi_entry!({
        if m.is_null() {
            return;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        // SAFETY: `map` is live, so the values and keys its entries hold are.
        unsafe {
            visit_held(map, |kind, held| {
                crate::c_abi::rc::mark_shared_child(kind, held);
            });
        }
        map.storage.mark_shared();
    });
}

/// Calls `f` with each heap value in `map` and its child kind
/// ([`gossamer_abi::rc`]).
///
/// # Safety
/// `map` is live and not written during the call.
pub(crate) unsafe fn visit_held(map: &GosMap, mut f: impl FnMut(i64, *mut u8)) {
    use gossamer_abi::rc;
    let kind = owner_child_kind(map_value_owner(map));
    let mut value = |word: i64| {
        if let Some(kind) = kind
            && word != 0
        {
            f(kind, std::ptr::with_exposed_provenance_mut(word as usize));
        }
    };
    let storage = map.storage.read();
    // Values that hold nothing leave only an enum key's node to visit.
    if kind.is_none() && !matches!(&*storage, MapStorage::EkeyVal { .. }) {
        return;
    }
    match &*storage {
        MapStorage::I64I64(inner) => inner.values().for_each(|&v| value(v)),
        MapStorage::StrI64(inner) | MapStorage::SkeyVal { entries: inner, .. } => {
            inner.values().for_each(|&v| value(v));
        }
        MapStorage::EkeyVal { entries } => {
            entries.values().for_each(|entry| value(entry.value));
            for entry in entries.values() {
                if !entry.key_node.is_null() {
                    f(rc::RC_CHILD_RC, entry.key_node);
                }
            }
        }
        _ => {}
    }
}

/// The child kind ([`gossamer_abi::rc`]) of a value of the owner class
/// `owner`, when such a value holds anything.
pub(crate) fn owner_child_kind(owner: u8) -> Option<i64> {
    use gossamer_abi::rc;
    match owner {
        MAP_VALUE_RC | MAP_VALUE_STR => Some(rc::RC_CHILD_RC),
        MAP_VALUE_VEC => Some(rc::RC_CHILD_VEC),
        MAP_VALUE_MAP => Some(rc::RC_CHILD_MAP),
        MAP_VALUE_SET => Some(rc::RC_CHILD_SET),
        MAP_VALUE_DEQUE => Some(rc::RC_CHILD_DEQUE),
        MAP_VALUE_HEAP => Some(rc::RC_CHILD_HEAP),
        MAP_VALUE_WEAK => Some(rc::RC_CHILD_WEAK),
        _ => None,
    }
}

/// Marks the value word `word` of the owner class `owner` shared across
/// goroutines.
///
/// # Safety
///
/// `word` is a live value of the owner class `owner`, or 0.
unsafe fn mark_value_shared(owner: u8, word: i64) {
    if let Some(kind) = owner_child_kind(owner)
        && word != 0
    {
        // SAFETY: as this function's contract states.
        unsafe {
            crate::c_abi::rc::mark_shared_child(
                kind,
                std::ptr::with_exposed_provenance_mut(word as usize),
            );
        }
    }
}

/// Estimated size of a map's table in bytes, not counting key text.
pub(crate) fn held_bytes(map: &GosMap) -> usize {
    const ENTRY_BYTES: usize = 48;
    std::mem::size_of::<GosMap>() + map.storage.read().len().saturating_mul(ENTRY_BYTES)
}

/// Whether dropping a key of `map` runs any cleanup code.
pub(crate) fn keys_clean_up(map: &GosMap) -> bool {
    map.held_keys.load(Ordering::Acquire)
}

/// Whether nothing `map` holds can have a cleanup: its values are plain or
/// strings, and its keys keep no value of their own.
pub(crate) fn holds_no_cleanup(map: &GosMap) -> bool {
    matches!(map_value_owner(map), MAP_VALUE_NONE | MAP_VALUE_STR)
        && !keys_clean_up(map)
        && !matches!(&*map.storage.read(), MapStorage::EkeyVal { .. })
}

/// Gives `map`, which `Frozen` holds and nothing writes, a table any thread
/// reads without a lock. The map keeps a reference to the table until it is freed;
/// a write would still take the lock and give the map a table of its own.
pub(crate) fn map_freeze(map: &GosMap) {
    let owner = map_value_owner(map);
    let mut guard = map.storage.lock();
    if !guard.pinned.load(Ordering::Relaxed).is_null() {
        return;
    }
    let table = match guard.table().share(owner).shared {
        Some((table, _)) => table,
        // An empty map has no table to share.
        None => Arc::new(MapStorage::Empty),
    };
    let raw = Arc::into_raw(table).cast_mut();
    map.storage.frozen_owner.store(owner, Ordering::Relaxed);
    map.storage.frozen.store(raw, Ordering::Release);
    guard.pinned.store(raw, Ordering::Release);
}

/// Releases the reference to its frozen table a map being freed holds, releasing
/// the table's values when that share was the last.
///
/// # Safety
///
/// `map` is being freed: nothing reads it any more.
unsafe fn release_frozen_table(map: &GosMap) {
    let frozen = map
        .storage
        .frozen
        .swap(std::ptr::null_mut(), Ordering::AcqRel);
    if frozen.is_null() {
        return;
    }
    let _ = map.storage.pinned.compare_exchange(
        frozen,
        std::ptr::null_mut(),
        Ordering::AcqRel,
        Ordering::Relaxed,
    );
    // SAFETY: `frozen` is the reference `map_freeze` took with `Arc::into_raw`.
    let table = unsafe { Arc::from_raw(frozen.cast_const()) };
    if let Some(last) = Arc::into_inner(table) {
        // SAFETY: this was the last reference of the table, whose values are of the class recorded
        // when it was frozen.
        unsafe { release_storage_entries(map.storage.frozen_owner.load(Ordering::Relaxed), &last) };
    }
}

/// Pins `map` so any thread can read it without a lock. Its table is never
/// freed. A write still takes the lock, copies the table, and makes later
/// readers use the lock.
pub(crate) fn map_pin(map: &GosMap) {
    let owner = map_value_owner(map);
    map.storage.mark_shared();
    let mut guard = map.storage.lock();
    if !guard.pinned.load(Ordering::Relaxed).is_null() {
        return;
    }
    let table = match guard.table().share(owner).shared {
        Some((table, _)) => table,
        // An empty map has no table to share.
        None => Arc::new(MapStorage::Empty),
    };
    guard
        .pinned
        .store(Arc::into_raw(table).cast_mut(), Ordering::Release);
}

/// Marks `map` as the map a `MutexCell` guards (see `BiasedLock::cell_guarded`).
///
/// # Safety
///
/// `map` is live, and from now on reached only through the cell's gate.
pub(crate) unsafe fn mark_cell_guarded(map: *const GosMap) {
    // SAFETY: as this function's contract states.
    unsafe { &*map }
        .storage
        .cell_guarded
        .store(true, Ordering::Release);
}

/// A map's operations for the walks over every container kind.
pub(crate) const MAP_OPS: crate::c_abi::kind_ops::KindOps = crate::c_abi::kind_ops::KindOps {
    // SAFETY: the walks pass a live map handle (`KindOps`).
    clone: |handle| unsafe { gos_rt_map_clone(handle.cast()).cast() },
    // SAFETY: the walks pass a live map handle (`KindOps`).
    free: |handle| unsafe { gos_rt_map_free(handle.cast()) },
    // SAFETY: the walks pass a live map handle (`KindOps`).
    mark_shared: Some(|handle| unsafe { gos_rt_map_mark_shared(handle.cast()) }),
};

/// Boxes `map` as a runtime handle, or places it in the innermost open
/// region, which finalizes it at its pop.
fn map_handle(map: GosMap) -> *mut GosMap {
    crate::c_abi::kind_ops::register(crate::c_abi::kind_ops::Kind::Map, MAP_OPS);
    crate::c_abi::rc::region_alloc_handle(map, finalize_region_map)
        .unwrap_or_else(|map| Box::into_raw(Box::new(map)))
}

/// Releases the entries of a map its region placed and drops it in place.
///
/// # Safety
///
/// `p` is a map `map_handle` placed in a region, finalized once, at its pop.
unsafe fn finalize_region_map(p: *mut u8) {
    let m = p.cast::<GosMap>();
    crate::c_abi::ledger::map_dec();
    {
        // SAFETY: `m` is the live map this finalizer was registered for.
        let map = unsafe { &*m };
        // SAFETY: the map is being finalized.
        unsafe { release_frozen_table(map) };
        let mut storage = map.storage.lock();
        // SAFETY: the table belongs to the map being finalized.
        unsafe { storage.table().release_entries(map_value_owner(map)) };
    }
    // SAFETY: the map is dropped once, in place; its region reclaims the storage.
    unsafe { std::ptr::drop_in_place(m) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_free(m: *mut GosMap) {
    ffi_entry!({
        // A map in region storage is finalized by its region's pop.
        if m.is_null() || crate::c_abi::rc::in_region_arena(m.cast()) {
            return;
        }
        // SAFETY: `m` is non-null (checked above) and live (C-ABI contract).
        if release_extra_holder(unsafe { &(*m).extra_holders }) {
            return;
        }
        crate::c_abi::ledger::map_dec();
        // SAFETY: `m` is non-null (checked above) and is the map `gos_rt_map_new` boxed, whose
        // last owner frees it here (C-ABI contract).
        let boxed = unsafe { Box::from_raw(m) };
        // SAFETY: the map is being freed.
        unsafe { release_frozen_table(&boxed) };
        {
            let mut storage = boxed.storage.lock();
            // SAFETY: the table belonged to the map being freed.
            unsafe { storage.table().release_entries(map_value_owner(&boxed)) };
        }
        drop(boxed);
    });
}

/// Frees the map a by-value aggregate field owns and nulls the slot.
///
/// `slot` is the field's storage address. Nulling makes the release
/// idempotent, so the drop pass may book it at more than one exit edge of the
/// same field without the second booking touching a freed map. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_field_release(slot: *mut *mut GosMap) {
    ffi_entry!({
        // A field of an aggregate in region storage is reclaimed by its
        // region's pop, which may already have run.
        if slot.is_null() || crate::c_abi::rc::in_region_arena(slot.cast()) {
            return;
        }
        // SAFETY: `slot` is this shim's field argument, non-null (checked above), holding a `Map`
        // handle (C-ABI contract).
        let m = unsafe { slot.read_unaligned() };
        if m.is_null() {
            return;
        }
        // SAFETY: `slot` is the field read just above.
        unsafe { slot.write_unaligned(std::ptr::null_mut()) };
        // SAFETY: `m` is non-null (checked above) and is the field's own map, which it held
        // alone.
        unsafe { gos_rt_map_free(m) };
    });
}

/// Replaces the map a by-value aggregate field holds with its own clone.
///
/// `slot` is the field's storage address. Emitted after a copy that would
/// otherwise leave two aggregates naming one map: a `GosMap` has no reference
/// count, so a copied field takes a value of its own the way a map binding
/// does. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_field_clone(slot: *mut *mut GosMap) {
    ffi_entry!({
        if slot.is_null() {
            return;
        }
        // SAFETY: `slot` is this shim's field argument, non-null (checked above), holding a `Map`
        // handle (C-ABI contract).
        let m = unsafe { slot.read_unaligned() };
        if m.is_null() {
            return;
        }
        // SAFETY: `m` is non-null (checked above) and the field's live map.
        let cloned = unsafe { crate::c_abi::gos_rt_map_clone(m) };
        // SAFETY: `slot` is the field read just above.
        unsafe { slot.write_unaligned(cloned) };
    });
}

/// Wire shape of `gossamer_binding::native::BindingGosMap`. Defined
/// here (as a private type) so the dedicated free helper can box it
/// back without the runtime depending on the binding crate. The two
/// fields are pointers to `GosVec`-headed parallel arrays; the
/// binding crate's `make_gos_map` constructs both with
/// `Box::into_raw(Box::new(...))` so the matching free path walks
/// the same `Box`-shaped allocation.
#[repr(C)]
struct BindingGosMapLayout {
    keys: *mut GosVec,
    values: *mut GosVec,
}

/// Drops a binding-side map (a `BindingGosMap` from
/// `gossamer-binding`'s `native.rs`). Walks the two inner `GosVec`
/// pointers, freeing each via [`gos_rt_vec_free`], then drops the
/// outer `Box<BindingGosMapLayout>` allocation. Idempotent on null.
///
/// This is intentionally a separate symbol from [`gos_rt_map_free`]
/// because the two structs share a name across crates but have
/// incompatible layouts (one wraps a `parking_lot::Mutex<...>`, the
/// other is two raw pointers). Sending a binding-side pointer
/// through `gos_rt_map_free` would drop a `Mutex` over uninitialised
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_binding_map_free(m: *mut u8) {
    ffi_entry!({
        if m.is_null() {
            return;
        }
        // SAFETY: `m` is non-null (checked above) and is the binding layout
        // `gos_rt_binding_map_new` boxed (C-ABI contract).
        let boxed = unsafe { Box::from_raw(m.cast::<BindingGosMapLayout>()) };
        // SAFETY: the layout's fields are the buffers the binding boxed alongside it.
        unsafe {
            gos_rt_vec_free(boxed.keys);
            gos_rt_vec_free(boxed.values);
        }
        drop(boxed);
    });
}

/// Drops a `Vec` allocated by [`gos_rt_vec_new`] /
/// [`gos_rt_vec_with_capacity`] / [`gos_rt_vec_new_typed`]. Frees
/// the `GosVec` header, the backing element buffer, and - when
/// `elem_kind != PRIMITIVE` - every pointer-bearing element
/// payload (cstring, nested Vec, Map, Error). Null is a no-op.
///
/// # Ownership contract
///
/// `v` must be a live owning reference returned by this runtime. In
/// particular, callers must not pass a borrowed/region Vec, invoke this twice
/// for the same owning reference, or retain and use the pointer after this
/// function consumes its final reference. A raw pointer has no generation in
/// the stable ABI, so an address-only global live set cannot make stale-pointer
/// release sound: allocator reuse would let an old pointer release a new Vec.
/// The compiler's ownership lowering supplies this invariant; foreign callers
/// must model the same retain/release discipline.
///
/// The default `elem_kind = PRIMITIVE` path matches pre-0.6
/// behaviour: shallow free of the byte buffer. Typed vecs created
/// via `gos_rt_vec_new_typed` opt in to deep free.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_free(v: *mut GosVec) {
    ffi_entry!({
        // A header in region storage is reclaimed by its region's pop, which
        // may already have run: the address alone decides, before the header
        // is read.
        if v.is_null() || crate::c_abi::rc::in_region_arena(v.cast()) {
            return;
        }
        // Region-allocated vecs (header + buffer in arena slabs) are freed
        // wholesale at `arena_pop` - never individually. Touching them here
        // via `Box::from_raw` / `Vec::from_raw_parts` would corrupt the
        // global allocator (the memory isn't its). A view whose header sits in
        // its caller's frame owns nothing to free either.
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        if crate::c_abi::vec::vec_frees_nothing(unsafe { &*v }) {
            return;
        }
        // RC: atomic decrement. Reclaim only when this thread held the last
        // reference (old count was 1). An aliased Vec still has live holders.
        // `Release` on the decrement publishes this thread's prior writes to
        // the element payloads; the `Acquire` fence on the final drop then
        // observes every other holder's writes before teardown - the standard
        // Arc drop discipline, without which a weakly-ordered target (aarch64,
        // a shipped tier) could reclaim a buffer while a peer's store is still
        // in flight.
        // SAFETY: as above.
        let Some(old_rc) = crate::c_abi::vec::vec_release_count(unsafe { &*v }) else {
            return;
        };
        if crate::c_abi::vec::rc_trace_enabled() {
            crate::c_abi::vec::trace_count("VFREE  ", v, Some(old_rc));
        }
        // A count that was already zero means this reference was handed back
        // twice. Reclaiming again would return the block to the allocator a
        // second time, so the release stops here.
        if old_rc == 0 {
            // SAFETY: as above.
            report_released_twice(unsafe { &*v });
            return;
        }
        if old_rc > 1 {
            return;
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        // Elements that are vectors themselves come back here, as deep as the
        // value nests.
        // SAFETY: this release took the header's last share.
        gossamer_coro::with_room(|| unsafe { reclaim_vec(v) });
    });
}

/// Reports a release of `v` its count no longer covers, where `GOS_RC_CHECK`
/// or `GOS_RC_DEBUG` asks for it. The latter names the site, so the ownership
/// lowering that produced the release can be found.
// Out of line so that a release, which almost never comes here, keeps no
// stack space for it.
#[cold]
#[inline(never)]
fn report_released_twice(v: &GosVec) {
    // A header `GOS_RC_CHECK` kept after its last release reads zero.
    crate::c_abi::vec::check_vec_live(v, "released");
    if std::env::var_os("GOS_RC_DEBUG").is_some() {
        eprintln!(
            "gos_rt_vec_free: released a Vec whose count was already zero ({v:p})\n{}",
            std::backtrace::Backtrace::force_capture()
        );
    }
}

/// Frees `v`, a vector whose last share was just released: its elements,
/// buffer, side record, and header. Kept out of [`gos_rt_vec_free`] so a
/// release that leaves holders pays only for the count.
///
/// # Safety
///
/// `v` is a live, non-region vector header that no one else holds.
#[inline(never)]
unsafe fn reclaim_vec(v: *mut GosVec) {
    // SAFETY: `v` is live and this was its last share (contract).
    if unsafe { crate::c_abi::vec::free_shared_copy(v) } {
        return;
    }
    // SAFETY: as above.
    unsafe { reclaim_vec_and_buffer(v) };
}

/// Frees `v` with its elements and buffer, each only when no other header
/// holds it.
///
/// # Safety
///
/// As [`reclaim_vec`].
#[inline(never)]
unsafe fn reclaim_vec_and_buffer(v: *mut GosVec) {
    crate::c_abi::ledger::vec_dec();
    // SAFETY: `v` is live (this `unsafe fn`'s contract).
    if crate::c_abi::vec::vec_is_str_view(unsafe { &*v }) {
        // SAFETY: this was the view's last reference.
        unsafe { crate::c_abi::vec::free_str_view(v) };
        return;
    }
    // A window owns its header alone: the elements, buffer, and owner
    // metadata belong to the vec it aliases.
    // SAFETY: `v` is live (this `unsafe fn`'s contract).
    if crate::c_abi::vec::vec_is_window(unsafe { &*v }) {
        // SAFETY: the window is held alone here; its side record names its parent's.
        unsafe { crate::c_abi::vec::drop_vec_side(&mut *v) };
        // SAFETY: a window header is the compact `Box<GosVec>` `gos_rt_vec_window` made,
        // freed only here.
        drop(unsafe { Box::from_raw(v) });
        return;
    }
    // Non-region headers are a single `Box<InlineVec>` (header + inline
    // element buffer). The header's `ptr` for an inline vec aliases this
    // same allocation's buffer, so the deep-free walk below reads through
    // a pointer into the block. Drive that walk through the raw pointer
    // and reconstruct the owning `Box` only afterwards (its drop reclaims
    // the header block, including any inline buffer); a separately
    // allocated (split) buffer is reclaimed explicitly via
    // `free_vec_buffer`.
    // SAFETY: `v` is live (this `unsafe fn`'s contract).
    let compact_header = crate::c_abi::vec::vec_has_compact_header(unsafe { &*v });
    // SAFETY: as above.
    let tail_header = crate::c_abi::vec::vec_has_tail(unsafe { &*v });
    let inline_ptr = v.cast::<crate::c_abi::vec::InlineVec>();
    // SAFETY: `v` is live (this `unsafe fn`'s contract).
    let boxed = unsafe { &*v };
    // SAFETY: this was the header's last reference, and its buffer is
    // released with it.
    unsafe { vec_release_buffer(boxed) };
    // The side record goes after the deep-free walk, which reads the
    // element layout from it, and before the header block, so the address
    // never finds a record once the allocator hands it out again.
    // SAFETY: `v` is the vec being freed, held alone here.
    unsafe { crate::c_abi::vec::drop_vec_side(&mut *v) };
    if crate::c_abi::rc::rc_check_enabled() {
        // `GOS_RC_CHECK` keeps the header, its count poisoned, so a later
        // retain or release of it is caught rather than reaching memory the
        // allocator handed out again.
        // SAFETY: the header stays allocated; only its count changes.
        crate::c_abi::vec::vec_rc_atomic(unsafe { &*v }).store(
            crate::c_abi::vec::VEC_CHECK_POISON,
            std::sync::atomic::Ordering::Relaxed,
        );
        crate::c_abi::rc::record_last_release(v.addr());
        return;
    }
    // Reconstruct the owning box now that the self-referential walk is
    // done, so its drop reclaims the header block (and any inline buffer).
    if tail_header {
        // SAFETY: `v` is a tail header whose split buffer, if any, was freed above.
        unsafe { crate::c_abi::vec::free_tail_header(v) };
    } else if compact_header {
        // SAFETY: `v` is a compact header `Box::into_raw` made, freed only here.
        drop(unsafe { Box::from_raw(v) });
    } else {
        // SAFETY: `inline_ptr` is the inline header `Box::into_raw` made, freed only here.
        drop(unsafe { Box::from_raw(inline_ptr) });
    }
}

/// Releases the buffer of `boxed`, a vector giving it up: its share of a
/// buffer copies still hold, or, as the buffer's last holder, every element's
/// share and the buffer itself.
///
/// # Safety
///
/// `boxed` describes a live buffer its caller holds and gives up here; the
/// header itself is the caller's to free.
#[inline]
pub(crate) unsafe fn vec_release_buffer(boxed: &GosVec) {
    // Only a share raises a buffer's holder count, and it marks every header
    // holding the buffer, so an unmarked header is its buffer's one holder.
    if crate::c_abi::vec::vec_flags(boxed) & crate::c_abi::vec::VEC_SHARED_FLAG != 0
        && crate::c_abi::vec::vec_is_split(boxed)
        && !boxed.ptr.is_null()
        && !crate::c_abi::vec::vec_is_window(boxed)
        && !crate::c_abi::vec::vec_is_str_view(boxed)
    {
        // A buffer a copy shares outlives this holder: the copy releases the
        // elements with it. The count's lock orders this holder's reads
        // before the last holder tears the buffer down.
        if !crate::c_abi::vec::release_buffer_share(boxed.ptr.as_const_ptr()) {
            return;
        }
    }
    if !boxed.ptr.is_null() && boxed.cap > 0 {
        // Deep-free pointer-bearing element payloads BEFORE
        // reclaiming the backing buffer. Each branch walks the
        // first `len` slots - slots between `len` and `cap` were
        // never written and contain the zero-init produced by
        // `vec![0u8; bytes]` at construction time.
        // Guarded aggregate elements: release each element's
        // copy-blob children (set-gated in the walk) before the
        // buffer goes away.
        if boxed.elem_kind == vec_elem_kind::AGGR_GUARDED {
            // SAFETY: the vec being freed holds guarded aggregate elements, as its kind says.
            unsafe { crate::c_abi::vec::vec_release_guarded_elements(boxed) };
        }
        // Owned-slot-children elements (materializer shims): free
        // each live embedded string / nested vec, including slots a
        // consumer loop never reached (the early-`break` path).
        if boxed.elem_kind == vec_elem_kind::AGGR_OWNED {
            // SAFETY: the vec being freed holds owned-slot aggregate elements, as its kind
            // says.
            unsafe { crate::c_abi::vec::vec_release_owned_children(boxed) };
        }
        if !matches!(
            boxed.elem_kind,
            vec_elem_kind::PRIMITIVE | vec_elem_kind::SIGNED | vec_elem_kind::F32
        ) && boxed.elem_bytes as usize == 8
        {
            let count = boxed.len.max(0) as usize;
            // `ptr` is non-null and `cap > 0` (checked above); the loop
            // reads only the `count <= len <= cap` initialised 8-byte slots.
            let base = boxed.ptr;
            for i in 0..count {
                // Slots hold child pointers exposed as integers by the
                // flat-slot ABI in a byte buffer with no 8-byte
                // alignment guarantee; read unaligned and recover
                // provenance before the dereferencing free.
                // SAFETY: slot `i` is below `count`, inside the initialised
                // part of the buffer.
                let raw = unsafe { crate::c_abi::vec::slot_read_word(base.add(i * 8)) }
                    .expose_provenance();
                if raw == 0 {
                    continue;
                }
                let slot: *mut u8 = std::ptr::with_exposed_provenance_mut(raw);
                match boxed.elem_kind {
                    vec_elem_kind::STRING => {
                        // SAFETY: each slot in a STRING-typed vec holds a
                        // compiler-typed string, so its owner header is
                        // read directly, as every other release of a
                        // STRING slot does.
                        unsafe {
                            crate::c_abi::string::gos_rt_str_free_typed(slot.cast::<c_char>());
                        };
                    }
                    vec_elem_kind::VEC => {
                        // SAFETY: a `VEC`-kind vec owns each non-null element.
                        unsafe { gos_rt_vec_free(slot.cast::<GosVec>()) };
                    }
                    vec_elem_kind::MAP => {
                        // SAFETY: a `MAP`-kind vec owns each non-null element.
                        unsafe { gos_rt_map_free(slot.cast::<GosMap>()) };
                    }
                    vec_elem_kind::ERROR => {
                        // Each element is a share of an error cell.
                        // SAFETY: an `ERROR`-kind vec holds a share of each non-null element.
                        unsafe { crate::c_abi::rc::gos_rt_rc_release(slot) };
                    }
                    vec_elem_kind::RC_ENUM => {
                        // The vec owns each enum-node element (the push
                        // moved the frame's share in); release cascades
                        // through the node's own child meta.
                        // SAFETY: an `RC_ENUM`-kind vec holds a share of each non-null
                        // element.
                        unsafe { crate::c_abi::rc::gos_rt_rc_release(slot) };
                    }
                    vec_elem_kind::WEAK => {
                        // SAFETY: a `WEAK`-kind vec holds a weak share of each non-null
                        // element.
                        unsafe { crate::c_abi::rc::gos_rt_rc_weak_release(slot) };
                    }
                    vec_elem_kind::JSON => {
                        // Each element is a handle holding a share of the
                        // document's tree; the tree dies with its last one.
                        // SAFETY: a `JSON`-kind vec owns each non-null element's handle.
                        unsafe { crate::c_abi::json::gos_rt_json_free(slot.cast()) };
                    }
                    _ => {}
                }
            }
        }
        // Reclaim the element buffer only when it is a standalone
        // (split) allocation; an inline buffer is part of the header
        // block and goes away with `drop(inline_box)` below.
        if crate::c_abi::vec::vec_is_split(boxed) {
            let bytes = (boxed.cap as usize) * (boxed.elem_bytes as usize);
            // SAFETY: a split vec's buffer came from `alloc_vec_buffer(bytes)`.
            unsafe {
                crate::c_abi::vec::free_vec_buffer(boxed.ptr.as_ptr(), bytes);
            }
        }
    }
}

/// Drops a `HashSet` allocated by [`gos_rt_set_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_free(s: *mut GosSet) {
    ffi_entry!({
        // A set in region storage is finalized by its region's pop.
        if s.is_null() || crate::c_abi::rc::in_region_arena(s.cast()) {
            return;
        }
        // SAFETY: `s` is non-null (checked above) and live (C-ABI contract).
        if release_extra_holder(unsafe { (*s).extra_holders() }) {
            return;
        }
        crate::c_abi::ledger::set_dec();
        // SAFETY: `s` is non-null (checked above) and is the set `gos_rt_set_new` boxed, whose
        // last owner frees it here (C-ABI contract).
        drop(unsafe { Box::from_raw(s) });
    });
}

/// Gives back one of the owners beyond the first that `holders` counts,
/// answering false when there was none: the caller is the last owner and
/// reclaims the value.
pub(crate) fn release_extra_holder(holders: &AtomicU32) -> bool {
    let mut n = holders.load(Ordering::Acquire);
    while n > 0 {
        match holders.compare_exchange_weak(n, n - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(now) => n = now,
        }
    }
    false
}

/// Takes one more owner's share of a map, which [`gos_rt_map_free`] gives
/// back. A closure environment capturing the map holds one, so the table
/// lives until both the environment and the frame that built it let go.
///
/// # Safety
/// `m` is null or a live map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_retain(m: *mut GosMap) {
    if m.is_null() || crate::c_abi::rc::in_region_arena(m.cast()) {
        return;
    }
    // SAFETY: `m` is non-null (checked above) and live (this shim's contract).
    unsafe { (*m).extra_holders.fetch_add(1, Ordering::AcqRel) };
}

/// Whether a holder other than the caller shares the map `m`.
///
/// # Safety
/// `m` is a live map.
pub(crate) unsafe fn map_has_other_holders(m: *const GosMap) -> bool {
    // SAFETY: `m` is live (this function's contract).
    unsafe { (*m).extra_holders.load(Ordering::Acquire) > 0 }
}

/// [`gos_rt_map_retain`] for a `Set`, given back by [`gos_rt_set_free`].
///
/// # Safety
/// `s` is null or a live set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_retain(s: *mut GosSet) {
    if s.is_null() || crate::c_abi::rc::in_region_arena(s.cast()) {
        return;
    }
    // SAFETY: `s` is non-null (checked above) and live (this shim's contract).
    unsafe { (*s).extra_holders().fetch_add(1, Ordering::AcqRel) };
}

/// Snapshots the i64 keys of an i64-keyed `HashMap` into a fresh
/// `GosVec<i64>` for the for-loop lowerer to drive with the
/// regular `gos_rt_vec_*` helpers. Iteration order matches the
/// underlying `FxHashMap`'s order - undefined-but-stable per
/// process. Returns an empty vec for any other storage shape.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_keys_i64(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_keys_ordered(m, KeyOrder::Signed) }
    })
}

/// [`gos_rt_map_keys_i64`] for a map whose keys were declared `u64` /
/// `usize`, which order unsigned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_keys_u64(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_keys_ordered(m, KeyOrder::Unsigned) }
    })
}

/// The order an integer-stored key walks in: the signed word it is, or, for a
/// key declared `u64` / `usize`, the unsigned value its bits spell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum KeyOrder {
    #[default]
    Signed,
    Unsigned,
    /// Float bit patterns in IEEE total order: `-NaN < -inf < .. < -0.0 <
    /// 0.0 < .. < inf < NaN`, the order that keeps apart the keys a map's
    /// bitwise equality keeps apart.
    Float,
}

impl KeyOrder {
    /// The order of the scalars a key descriptor spells with `letter`, or of
    /// the elements of the sequence it does.
    const fn of_letter(letter: u8) -> Self {
        match letter {
            b'u' | b'U' => Self::Unsigned,
            b'f' | b'F' => Self::Float,
            _ => Self::Signed,
        }
    }

    /// A sort key that orders stored words the way this order does.
    pub(crate) const fn rank(self, key: i64) -> u64 {
        match self {
            Self::Signed => (key as u64) ^ (1 << 63),
            Self::Unsigned => key as u64,
            Self::Float => {
                let bits = key as u64;
                if bits >> 63 == 1 {
                    !bits
                } else {
                    bits | (1 << 63)
                }
            }
        }
    }

    /// The order `map`'s keys take: their float order when the map holds
    /// float keys, this one otherwise.
    fn for_map(self, map: &GosMap) -> Self {
        if map.float_keys.load(Ordering::Acquire) {
            Self::Float
        } else {
            self
        }
    }
}

/// Marks `m` as keyed by floats, whose stored words order by value rather
/// than as integers. Emitted by the MIR lowering right after construction.
/// Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_float_keys(m: *mut GosMap) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    let map = unsafe { &*m };
    map.float_keys.store(true, Ordering::Release);
    let mut storage = map.storage.lock();
    if storage.len() == 0 {
        storage.reorder(map);
    }
}

/// Makes `m` a `BTreeMap`: its entries live in the ordered tree, keyed in
/// the order its key type takes (`unsigned` for `u64` / `usize` words).
/// Emitted by the MIR lowering right after construction, while the map is
/// still empty. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_ordered(m: *mut GosMap, unsigned: i64) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    let map = unsafe { &*m };
    let order = if unsigned == 0 {
        MAP_ORDERED_SIGNED
    } else {
        MAP_ORDERED_UNSIGNED
    };
    map.ordered.store(order, Ordering::Release);
    let mut storage = map.storage.lock();
    if storage.len() == 0 {
        storage.reorder(map);
    }
}

/// How a `BTreeMap` range's `mode` word spells its bounds: a lower bound is
/// present, an upper bound is present, and the upper bound is inclusive.
const RANGE_HAS_LO: i64 = 1;
const RANGE_HAS_HI: i64 = 2;
const RANGE_HI_INCLUSIVE: i64 = 4;

/// A new `BTreeMap` of the entries of `m` between two bounds, each ranked by
/// `rank(key, inclusive)`.
unsafe fn map_range(
    m: *mut GosMap,
    mode: i64,
    rank: impl Fn(&MapStorage, bool, bool) -> usize,
) -> *mut GosMap {
    if m.is_null() {
        return gos_rt_map_new(8, 8);
    }
    let (lo, hi) = {
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let storage = unsafe { &*m }.storage.read();
        let lo = if mode & RANGE_HAS_LO != 0 {
            rank(&storage, true, false)
        } else {
            0
        };
        let hi = if mode & RANGE_HAS_HI != 0 {
            rank(&storage, false, mode & RANGE_HI_INCLUSIVE != 0)
        } else {
            usize::MAX
        };
        (lo, hi)
    };
    // SAFETY: this `unsafe fn`'s caller passes `m` null or live, which the window accepts.
    unsafe { gos_rt_map_window(m, lo as i64, hi.min(i64::MAX as usize) as i64, 0) }
}

/// `m.range(lo..hi)` on a `BTreeMap` keyed by words: a new map of the
/// entries between the bounds `mode` names (`RANGE_HAS_LO`, ...).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_range_i64(
    m: *mut GosMap,
    lo: i64,
    hi: i64,
    mode: i64,
) -> *mut GosMap {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract).
        unsafe {
            map_range(m, mode, |s, low, incl| {
                s.rank_word(if low { lo } else { hi }, incl)
            })
        }
    })
}

/// [`gos_rt_map_range_i64`] for `String` keys.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_range_typed_str(
    m: *mut GosMap,
    lo: *const c_char,
    hi: *const c_char,
    mode: i64,
) -> *mut GosMap {
    ffi_entry!({
        let bytes = |p: *const c_char| -> &[u8] {
            if p.is_null() {
                &[]
            } else {
                // SAFETY: `p` is non-null (checked above) and one of this shim's string arguments
                // (C-ABI contract).
                unsafe { crate::c_abi::gos_str_arg_bytes(p) }
            }
        };
        let (lo, hi) = (bytes(lo), bytes(hi));
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract).
        unsafe {
            map_range(m, mode, |s, low, incl| {
                s.rank_bytes(if low { lo } else { hi }, incl)
            })
        }
    })
}

/// [`gos_rt_map_range_i64`] for struct / tuple keys encoded under `desc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_range_skey(
    m: *mut GosMap,
    lo: *const u8,
    desc: *const c_char,
    hi: *const u8,
    mode: i64,
) -> *mut GosMap {
    ffi_entry!({
        // SAFETY: `m`, `lo`, `desc` are this shim's arguments, live for the call (C-ABI contract)
        // or null, which `skey_bytes` accepts.
        let lo = unsafe { skey_bytes(m, lo, desc) }.unwrap_or_default();
        // SAFETY: `m`, `hi`, `desc` are this shim's arguments, live for the call (C-ABI contract)
        // or null, which `skey_bytes` accepts.
        let hi = unsafe { skey_bytes(m, hi, desc) }.unwrap_or_default();
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract).
        unsafe {
            map_range(m, mode, |s, low, incl| {
                s.rank_bytes(if low { &lo } else { &hi }, incl)
            })
        }
    })
}

/// [`gos_rt_map_range_i64`] for enum keys.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_range_ekey(
    m: *mut GosMap,
    lo: *mut u8,
    desc: *const i64,
    hi: *mut u8,
    mode: i64,
) -> *mut GosMap {
    ffi_entry!({
        // SAFETY: `m`, `lo`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract), which `ekey_bytes` accepts.
        let lo = unsafe { ekey_bytes(m, lo, desc) }.unwrap_or_default();
        // SAFETY: `m`, `hi`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract), which `ekey_bytes` accepts.
        let hi = unsafe { ekey_bytes(m, hi, desc) }.unwrap_or_default();
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract).
        unsafe {
            map_range(m, mode, |s, low, incl| {
                s.rank_bytes(if low { &lo } else { &hi }, incl)
            })
        }
    })
}

/// A new `BTreeMap` holding the entries of `m` ranked `lo..hi` (clamped to
/// the map; a negative `lo` counts back from the end), moved out of `m` when
/// `take` is non-zero and copied otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_window(
    m: *mut GosMap,
    lo: i64,
    hi: i64,
    take: i64,
) -> *mut GosMap {
    ffi_entry!({
        if m.is_null() {
            return gos_rt_map_new(8, 8);
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let len = map.len_cache.get().max(0) as usize;
        // A negative `lo` counts back from the end: `-1` is the last entry.
        let lo = if lo < 0 {
            lo.saturating_add(len as i64)
        } else {
            lo
        };
        let lo = lo.clamp(0, len as i64) as usize;
        let hi = (hi.clamp(0, len as i64) as usize).max(lo);
        let owner = map_value_owner(map);
        let window = map.storage.lock().window(lo, hi, take != 0, owner);
        let count = window.len() as i64;
        if take != 0 {
            map.len_cache.add(-count);
        }
        crate::c_abi::ledger::map_inc();
        map_handle(GosMap {
            len_cache: MapLen::new(count),
            storage: BiasedLock::new(MapTable::own(window)),
            value_owner: AtomicU8::new(owner),
            float_keys: std::sync::atomic::AtomicBool::new(map.float_keys.load(Ordering::Acquire)),
            ordered: AtomicU8::new(map.ordered.load(Ordering::Acquire)),
            user_cmp: std::sync::atomic::AtomicUsize::new(map.user_cmp.load(Ordering::Acquire)),
            user_cmp_form: std::sync::atomic::AtomicU8::new(
                map.user_cmp_form.load(Ordering::Acquire),
            ),
            held_keys: std::sync::atomic::AtomicBool::new(map.held_keys.load(Ordering::Acquire)),
            extra_holders: AtomicU32::new(0),
        })
    })
}

/// Makes `m` a `BTreeMap` ordered by its key type's own `cmp`, at `cmp_addr`,
/// or by the description there, as `form` ([`gossamer_abi::cmp_form`]) says. Emitted by
/// the MIR lowering right after construction, while the map is still empty.
/// Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_set_ordered_by(
    m: *mut GosMap,
    cmp_addr: i64,
    form: i64,
    unsigned: i64,
) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    let map = unsafe { &*m };
    map.user_cmp
        .store(cmp_addr.max(0) as usize, Ordering::Release);
    map.user_cmp_form.store(form as u8, Ordering::Release);
    // SAFETY: `m` is this shim's `Map` argument, non-null and live (checked above; C-ABI
    // contract).
    unsafe { gos_rt_map_set_ordered(m, unsigned) };
}

unsafe fn map_keys_ordered(m: *const GosMap, order: KeyOrder) -> *mut GosVec {
    {
        if m.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        // The snapshot's length is the map's, so it is allocated once.
        let out = crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
            8,
            storage.len() as i64,
            vec_elem_kind::PRIMITIVE,
        );
        let push_key = |k: &i64| {
            let bytes = k.to_ne_bytes();
            // SAFETY: `out` is the live vec made above, and `bytes` one 8-byte key.
            unsafe { gos_rt_vec_push(out, bytes.as_ptr()) };
        };
        // Sort by key for deterministic order that matches `values()`,
        // `iter()`, and the VM (a `FxHashMap`'s bucket order is neither
        // stable nor the same across tiers).
        let (mut keys, ordered): (Vec<i64>, bool) = match &*storage {
            MapStorage::I64I64(inner) => (inner.keys().copied().collect(), inner.is_ordered()),
            MapStorage::I64Str(inner) => (inner.keys().copied().collect(), inner.is_ordered()),
            _ => (Vec::new(), true),
        };
        if !ordered {
            keys.sort_unstable_by_key(|key| order.for_map(map).rank(*key));
        }
        keys.iter().for_each(push_key);
        out
    }
}

/// Snapshots the i64 values of an i64-valued `HashMap` into a
/// fresh `GosVec<i64>`. Pairs with `gos_rt_map_keys_i64` for
/// `for v in m.values()` lowering. Empty vec for non-i64-valued
/// storage shapes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_values_i64(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_values_ordered(m, KeyOrder::Signed) }
    })
}

/// [`gos_rt_map_values_i64`] for a map whose keys were declared `u64` /
/// `usize`: the values in unsigned key order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_values_u64(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_values_ordered(m, KeyOrder::Unsigned) }
    })
}

/// The values of a map whose value is an `Option` / `Result`, as a vec of the
/// two-word carriers in key order.
///
/// Such a value is stored boxed, so each stored word is the address of the
/// carrier. The words are copied as they are: compiled code tags the vec with
/// its element layout and then has it take a share of each payload
/// (`gos_rt_vec_share_elements`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_values_carrier(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_values_carrier_ordered(m, KeyOrder::Signed) }
    })
}

/// [`gos_rt_map_values_carrier`] for a map whose keys were declared `u64` /
/// `usize`: the values in unsigned key order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_values_carrier_u64(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_values_carrier_ordered(m, KeyOrder::Unsigned) }
    })
}

unsafe fn map_values_carrier_ordered(m: *const GosMap, order: KeyOrder) -> *mut GosVec {
    // SAFETY: this `unsafe fn`'s caller passes `m` null or live.
    let boxes = unsafe { map_values_ordered(m, order) };
    let out = crate::c_abi::vec::gos_rt_vec_new_typed(16, vec_elem_kind::PRIMITIVE);
    if boxes.is_null() {
        return out;
    }
    // SAFETY: `boxes` is non-null (checked above), the vec the snapshot just built.
    let words = unsafe { &*boxes };
    let boxed_at = |index: usize| -> *mut u8 {
        // SAFETY: a values snapshot holds one 8-byte word per entry.
        let word = unsafe {
            words
                .ptr
                .as_ptr()
                .add(index * 8)
                .cast::<i64>()
                .read_unaligned()
        };
        std::ptr::with_exposed_provenance_mut(word as usize)
    };
    let count = words.len.max(0) as usize;
    for index in 0..count {
        let boxed = boxed_at(index);
        if boxed.is_null() {
            continue;
        }
        // SAFETY: the stored word addresses the entry's two-word carrier.
        unsafe { gos_rt_vec_push(out, boxed.cast_const()) };
    }
    // SAFETY: `boxes` is the snapshot built above, owned here.
    unsafe { gos_rt_vec_free(boxes) };
    out
}

unsafe fn map_values_ordered(m: *const GosMap, order: KeyOrder) -> *mut GosVec {
    {
        if m.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        // The snapshot's length is the map's, so it is allocated once.
        let out = crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
            8,
            storage.len() as i64,
            vec_elem_kind::PRIMITIVE,
        );
        // Emit values in key-sorted order so `keys()` / `values()` /
        // `iter()` agree and the order is deterministic across tiers.
        let push_val = |v: i64| {
            let bytes = v.to_ne_bytes();
            // SAFETY: `out` is the live vec made above, and `bytes` one 8-byte value.
            unsafe { gos_rt_vec_push(out, bytes.as_ptr()) };
        };
        match &*storage {
            MapStorage::I64I64(inner) => {
                let mut entries: Vec<(i64, i64)> = inner.iter().map(|(k, v)| (*k, *v)).collect();
                if !inner.is_ordered() {
                    entries.sort_unstable_by_key(|(k, _)| order.for_map(map).rank(*k));
                }
                for (_, v) in entries {
                    push_val(v);
                }
            }
            MapStorage::StrI64(inner) => {
                let rows = sorted_by_byte_key(inner.iter().map(|(k, v)| (k.as_slice(), *v)));
                for (_, _, v) in rows {
                    push_val(v);
                }
            }
            MapStorage::SkeyVal { entries, desc } => {
                let mut rows: Vec<(&[u8], i64)> =
                    entries.iter().map(|(k, v)| (k.as_slice(), *v)).collect();
                if !entries.is_ordered() {
                    rows.sort_by_cached_key(|(key, _)| skey_order(key, desc));
                }
                for (_, v) in rows {
                    push_val(v);
                }
            }
            // Canonical-key order, the order `gos_rt_map_keys_ekey` snapshots
            // the nodes in.
            MapStorage::EkeyVal { entries } => {
                let mut rows: Vec<(&[u8], i64)> = entries
                    .iter()
                    .map(|(k, e)| (k.as_slice(), e.value))
                    .collect();
                if !entries.is_ordered() {
                    rows.sort_by(|a, b| a.0.cmp(b.0));
                }
                for (_, v) in rows {
                    push_val(v);
                }
            }
            _ => {}
        }
        out
    }
}

/// Snapshots the string keys of a string-keyed `HashMap` into a
/// fresh `GosVec<*mut c_char>`. Each key is freshly allocated in
/// the GC arena so the slot value is the same `*mut c_char`
/// representation Gossamer's `String` type uses elsewhere.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_keys_str(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // STRING-typed: the snapshot owns its key strings, so
        // `gos_rt_vec_free` reclaims them even on early `break`.
        if m.is_null() {
            return crate::c_abi::vec::gos_rt_vec_new_typed(8, vec_elem_kind::STRING);
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        // The snapshot's length is the map's, so it is allocated once.
        let out = crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
            8,
            storage.len() as i64,
            vec_elem_kind::STRING,
        );
        let push_key = |k: &[u8]| {
            // An ASCII key needs no scan for its character index.
            let cstr = if k.is_ascii() {
                crate::c_abi::string::alloc_ascii_cstring(k)
            } else {
                alloc_cstring(k)
            };
            let slot = (cstr as usize as i64).to_ne_bytes();
            // SAFETY: `out` is the live vec made above, and `slot` one 8-byte string word.
            unsafe { gos_rt_vec_push(out, slot.as_ptr()) };
        };
        // A single key is in order already.
        let single = match &*storage {
            MapStorage::StrI64(inner) if inner.len() == 1 => {
                inner.keys().next().map(ByteKey::as_slice)
            }
            MapStorage::StrStr(inner) if inner.len() == 1 => {
                inner.keys().next().map(ByteKey::as_slice)
            }
            _ => None,
        };
        if let Some(key) = single {
            push_key(key);
            return out;
        }
        // Sort by key (lexicographic byte order, matching the VM's
        // `SmolStr` ordering) for deterministic, cross-tier order.
        let keys = match &*storage {
            MapStorage::StrI64(inner) => {
                sorted_by_byte_key(inner.keys().map(|k| (k.as_slice(), ())))
            }
            MapStorage::StrStr(inner) => {
                sorted_by_byte_key(inner.keys().map(|k| (k.as_slice(), ())))
            }
            _ => Vec::new(),
        };
        // SAFETY: `out` is the live vec made above.
        unsafe { crate::c_abi::vec::gos_rt_vec_reserve_exact(out, keys.len() as i64) };
        for (_, k, ()) in keys {
            push_key(k);
        }
        out
    })
}

/// Snapshots the string values of a string-valued `HashMap` into
/// a fresh `GosVec<*mut c_char>`. Mirrors `gos_rt_map_keys_str`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_values_str(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_values_str_ordered(m, KeyOrder::Signed) }
    })
}

unsafe fn map_values_str_ordered(m: *const GosMap, order: KeyOrder) -> *mut GosVec {
    {
        // STRING-typed - same ownership contract as `gos_rt_map_keys_str`.
        if m.is_null() {
            return crate::c_abi::vec::gos_rt_vec_new_typed(8, vec_elem_kind::STRING);
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        // The snapshot's length is the map's, so it is allocated once.
        let out = crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
            8,
            storage.len() as i64,
            vec_elem_kind::STRING,
        );
        let push_val = |v: &[u8]| {
            let cstr = alloc_cstring(v);
            let slot = (cstr as usize as i64).to_ne_bytes();
            // SAFETY: `out` is the live vec made above, and `slot` one 8-byte string word.
            unsafe { gos_rt_vec_push(out, slot.as_ptr()) };
        };
        // Values in key-sorted order so `keys()` / `values()` / `iter()`
        // agree and the order is deterministic across tiers.
        match &*storage {
            MapStorage::StrStr(inner) => {
                let entries = sorted_by_byte_key(inner.iter().map(|(k, v)| (k.as_slice(), &**v)));
                for (_, _, v) in entries {
                    push_val(v);
                }
            }
            MapStorage::I64Str(inner) => {
                let mut entries: Vec<(i64, &[u8])> =
                    inner.iter().map(|(k, v)| (*k, &**v)).collect();
                if !inner.is_ordered() {
                    entries.sort_unstable_by_key(|(k, _)| order.for_map(map).rank(*k));
                }
                for (_, v) in entries {
                    push_val(v);
                }
            }
            _ => {}
        }
        out
    }
}

/// Big-endian first eight bytes of `key`, zero-padded. When two keys'
/// prefixes differ they compare the way the full byte strings do: a shorter
/// key pads with the smallest byte, which is also where `<[u8]>::cmp` puts a
/// proper prefix.
#[inline]
fn byte_key_prefix(key: &[u8]) -> u64 {
    let mut word = [0u8; 8];
    let n = key.len().min(8);
    word[..n].copy_from_slice(&key[..n]);
    u64::from_be_bytes(word)
}

/// Collects byte-keyed rows sorted in `<[u8]>::cmp` key order. Each row
/// carries its key's prefix word: a large table is ordered by that word with a
/// radix sort, which never reads a key's heap bytes, and only rows sharing a
/// whole prefix are then compared by their full keys. Map keys are unique, so
/// the result is one order whichever way it is reached.
fn sorted_by_byte_key<'a, T: Copy>(
    rows: impl Iterator<Item = (&'a [u8], T)>,
) -> Vec<(u64, &'a [u8], T)> {
    let mut rows: Vec<(u64, &'a [u8], T)> = rows
        .map(|(key, value)| (byte_key_prefix(key), key, value))
        .collect();
    if rows.len() <= RADIX_SORT_MIN_ROWS {
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        return rows;
    }
    radix_sort_by_prefix(&mut rows);
    let mut start = 0;
    while start < rows.len() {
        let prefix = rows[start].0;
        let end = start
            + rows[start..]
                .iter()
                .take_while(|row| row.0 == prefix)
                .count();
        if end - start > 1 {
            rows[start..end].sort_unstable_by(|a, b| a.1.cmp(b.1));
        }
        start = end;
    }
    rows
}

/// Below this many rows a comparison sort touches less memory than the eight
/// histogram-and-scatter passes a radix sort makes.
const RADIX_SORT_MIN_ROWS: usize = 256;

/// Stable least-significant-byte radix sort on the prefix word. A byte
/// position every row agrees on is skipped, so a short-key table pays only
/// for the bytes its keys actually spell.
fn radix_sort_by_prefix<T: Copy + RadixRow>(rows: &mut Vec<T>) {
    let mut counts = [[0usize; 256]; 8];
    for row in rows.iter() {
        let word = row.radix_word();
        for (pass, count) in counts.iter_mut().enumerate() {
            count[((word >> (pass * 8)) & 0xff) as usize] += 1;
        }
    }
    let len = rows.len();
    let mut scratch: Vec<T> = rows.clone();
    let mut sorted_in_rows = true;
    for (pass, count) in counts.iter().enumerate() {
        if count.contains(&len) {
            continue;
        }
        let mut offsets = [0usize; 256];
        let mut next = 0;
        for (offset, &c) in offsets.iter_mut().zip(count.iter()) {
            *offset = next;
            next += c;
        }
        let (src, dst) = if sorted_in_rows {
            (&rows[..], &mut scratch[..])
        } else {
            (&scratch[..], &mut rows[..])
        };
        for row in src {
            let digit = ((row.radix_word() >> (pass * 8)) & 0xff) as usize;
            dst[offsets[digit]] = *row;
            offsets[digit] += 1;
        }
        sorted_in_rows = !sorted_in_rows;
    }
    if !sorted_in_rows {
        std::mem::swap(rows, &mut scratch);
    }
}

/// A row a radix sort orders by one 64-bit word.
trait RadixRow {
    fn radix_word(&self) -> u64;
}

impl<T> RadixRow for (u64, &[u8], T) {
    #[inline]
    fn radix_word(&self) -> u64 {
        self.0
    }
}

/// Appends every entry of a map to `out`, a `Vec<(K, V)>` of two-word slots,
/// in ascending key order - the order `keys()`, `values()`, and `iter()`
/// share on every tier. Keys and values are each a `String` or a
/// word-sized scalar; a string is written as a fresh copy the vec owns
/// outright, so nothing is retained on its way into the slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_entries_into(m: *const GosMap, out: *mut GosVec) {
    ffi_entry!({
        // SAFETY: `out` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(out) };
        // SAFETY: `m` and `out` are this shim's arguments, each null or live (C-ABI contract),
        // which the snapshot accepts.
        unsafe { map_entries_ordered(m, out, KeyOrder::Signed) }
    });
}

/// [`gos_rt_map_entries_into`] for a map whose keys were declared `u64` /
/// `usize`: the pairs in unsigned key order.
///
/// # Safety
/// As [`gos_rt_map_entries_into`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_entries_into_u64(m: *const GosMap, out: *mut GosVec) {
    ffi_entry!({
        // SAFETY: `out` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(out) };
        // SAFETY: `m` and `out` are this shim's arguments, each null or live (C-ABI contract),
        // which the snapshot accepts.
        unsafe { map_entries_ordered(m, out, KeyOrder::Unsigned) }
    });
}

unsafe fn map_entries_ordered(m: *const GosMap, out: *mut GosVec, order: KeyOrder) {
    {
        if m.is_null() || out.is_null() {
            return;
        }
        // SAFETY: `out` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Vec`.
        if unsafe { (*out).elem_bytes } != 16 {
            crate::c_abi::panic::panic_text("map entries need a two-word pair slot");
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        let string_word = |bytes: &[u8]| alloc_cstring(bytes) as usize as i64;
        let pairs: Vec<[i64; 2]> = match &*storage {
            MapStorage::Empty => Vec::new(),
            MapStorage::I64I64(inner) => {
                let mut rows: Vec<[i64; 2]> = inner.iter().map(|(k, v)| [*k, *v]).collect();
                if !inner.is_ordered() {
                    rows.sort_unstable_by_key(|row| order.for_map(map).rank(row[0]));
                }
                rows
            }
            MapStorage::I64Str(inner) => {
                let mut rows: Vec<(i64, &[u8])> = inner.iter().map(|(k, v)| (*k, &**v)).collect();
                if !inner.is_ordered() {
                    rows.sort_unstable_by_key(|(k, _)| order.for_map(map).rank(*k));
                }
                rows.into_iter().map(|(k, v)| [k, string_word(v)]).collect()
            }
            MapStorage::StrI64(inner) => {
                sorted_by_byte_key(inner.iter().map(|(k, v)| (k.as_slice(), *v)))
                    .into_iter()
                    .map(|(_, k, v)| [string_word(k), v])
                    .collect()
            }
            MapStorage::StrStr(inner) => {
                sorted_by_byte_key(inner.iter().map(|(k, v)| (k.as_slice(), &**v)))
                    .into_iter()
                    .map(|(_, k, v)| [string_word(k), string_word(v)])
                    .collect()
            }
            _ => {
                drop(storage);
                crate::c_abi::panic::panic_text(
                    "map read reached a storage shape this accessor does not handle",
                );
            }
        };
        drop(storage);
        // SAFETY: `out` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Vec`.
        let len = unsafe { (*out).len };
        // SAFETY: `out` is non-null and live (checked above).
        unsafe { crate::c_abi::vec::gos_rt_vec_reserve_exact(out, len + pairs.len() as i64) };
        // SAFETY: `out` is non-null and live, and `pairs` its new elements.
        unsafe { append_pair_slots(out, &pairs) };
    }
}

/// Appends two-word pair slots to a vec whose element is exactly one pair.
///
///
/// # Safety
///
/// `out` is a live vec with a 16-byte element, and any string pointer a
/// pair carries is a share the vec takes over.
unsafe fn append_pair_slots(out: *mut GosVec, pairs: &[[i64; 2]]) {
    // SAFETY: this `unsafe fn`'s caller passes `out` a live 16-byte-element `Vec`.
    let len = unsafe { (*out).len };
    // SAFETY: `out` is a live `Vec`.
    unsafe { crate::c_abi::vec::gos_rt_vec_reserve_exact(out, len + pairs.len() as i64) };
    // SAFETY: `out` is a live `Vec`, not otherwise accessed during this call.
    let vec = unsafe { &mut *out };
    // SAFETY: the reserve above made room for `pairs.len()` more 16-byte elements past `len`.
    let base = unsafe { vec.ptr.as_ptr().add(vec.len as usize * 16) };
    // SAFETY: the reserve above leaves room for every pair past `len`, and a
    // pair is exactly the vec's 16-byte slot.
    unsafe {
        std::ptr::copy_nonoverlapping(pairs.as_ptr().cast::<u8>(), base, pairs.len() * 16);
    }
    vec.len += pairs.len() as i64;
}

/// Appends to `out`, a `Vec<(K, V)>` of two-word slots, the one entry of a
/// scalar-valued map whose callback key is the greatest (`want_max`) or the
/// least, ties going to the entry whose map key sorts first. That is the entry
/// a walk in ascending key order keeps, found here without ordering the table.
///
/// The lowering routes a callback here only when its body has no observable
/// effect, so the order it runs in is not visible, and, for a string-keyed map,
/// when it never reads the key: the pair it is handed carries the value beside
/// a null key word.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_select_by_key_into(
    m: *const GosMap,
    out: *mut GosVec,
    env: *const u8,
    key_is_f64: i64,
    want_max: i64,
) {
    use crate::c_abi::iter_cross::{SortKey, env_fn_addr, key_of_ptr};
    ffi_entry_passthrough!({
        if m.is_null() || out.is_null() {
            return;
        }
        // SAFETY: `out` is a handle from compiled code, checked non-null above and live for the whole call.
        if unsafe { (*out).elem_bytes } != 16 {
            crate::c_abi::panic::panic_text("map entries need a two-word pair slot");
        }
        // SAFETY: `env` is this shim's argument, as `env_fn_addr` requires (C-ABI contract).
        let Some(addr) = (unsafe { env_fn_addr(env) }) else {
            return;
        };
        let (key_is_f64, want_max) = (key_is_f64 != 0, want_max != 0);
        let key_of = |key_word: i64, value: i64| {
            let mut pair = [key_word, value];
            // SAFETY: `addr` is the callback the lowering stored for `env`, and
            // it reads the pair through the address for the call only.
            unsafe { key_of_ptr(env, addr, pair.as_mut_ptr().cast::<u8>(), key_is_f64) }
        };
        let displaces = |key: SortKey, best: SortKey, key_first: bool| {
            let ord = key.order(best);
            (if want_max { ord.is_gt() } else { ord.is_lt() }) || (ord.is_eq() && key_first)
        };
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        let winner: Option<[i64; 2]> = match &*storage {
            MapStorage::Empty => None,
            MapStorage::I64I64(inner) => {
                let mut best: Option<(SortKey, i64, i64)> = None;
                for (&k, &v) in inner {
                    let key = key_of(k, v);
                    if best.is_none_or(|(bk, bmk, _)| displaces(key, bk, k < bmk)) {
                        best = Some((key, k, v));
                    }
                }
                best.map(|(_, k, v)| [k, v])
            }
            MapStorage::StrI64(inner) => {
                let mut best: Option<(SortKey, &[u8], i64)> = None;
                for (k, &v) in inner {
                    let k = k.as_slice();
                    let key = key_of(0, v);
                    if best.is_none_or(|(bk, bmk, _)| displaces(key, bk, k < bmk)) {
                        best = Some((key, k, v));
                    }
                }
                best.map(|(_, k, v)| [alloc_cstring(k) as usize as i64, v])
            }
            _ => {
                drop(storage);
                crate::c_abi::panic::panic_text(
                    "map read reached a storage shape this accessor does not handle",
                );
            }
        };
        drop(storage);
        if let Some(pair) = winner {
            // SAFETY: `out` is this shim's `Vec` argument, live for the call (C-ABI contract).
            unsafe { append_pair_slots(out, &[pair]) };
        }
    });
}

fn empty_cstring() -> *mut c_char {
    alloc_cstring(b"")
}

/// Snapshots the aggregate keys of a struct- or tuple-keyed `HashMap` into a
/// fresh `GosVec` of flat element slots, in key-byte order so `keys()`,
/// `values()`, and `iter()` agree across tiers.
///
/// Each stored key is the encoding `build_skey_for_set` produced under the
/// map's own slot descriptor, so decoding it slot by slot rebuilds exactly the
/// aggregate the program inserted: a scalar slot is copied back verbatim and a
/// string slot is reallocated as a c-string the snapshot owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_keys_skey(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        if m.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        let MapStorage::SkeyVal { entries, desc } = &*storage else {
            return gos_rt_vec_new(8);
        };
        let slots = crate::c_abi::slot_key::desc_slots(desc).len();
        // A field-less key occupies the one slot every inline aggregate is
        // sized at, and decodes no content into it.
        let elem_bytes = crate::c_abi::slot_key::desc_elem_stride(desc) as u32;
        let mut keys: Vec<&[u8]> = entries.keys().map(ByteKey::as_slice).collect();
        if !entries.is_ordered() {
            keys.sort_by_cached_key(|key| skey_order(key, desc));
        }
        let out = {
            crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
                elem_bytes,
                keys.len() as i64,
                crate::c_abi::vec::flat_aggregate_kind(elem_bytes),
            )
        };
        let mut slot_buf = vec![0i64; slots.max(1)];
        let stored_slots = entries.keys_own_slots();
        for key in keys {
            if stored_slots {
                // The map keys by the slots themselves, and the snapshot is a
                // sequence of its own, so each element takes a share of the
                // words it names.
                // SAFETY: the slots hold the words the descriptor names.
                unsafe { crate::c_abi::slot_key::retain_slots(key, Some(desc), false) };
                // SAFETY: `out` is the live vec made above, and `key` one element of its width.
                unsafe { gos_rt_vec_push(out, key.as_ptr()) };
                continue;
            }
            if !decode_skey_into(key, desc, &mut slot_buf) {
                continue;
            }
            // SAFETY: `out` is the live vec made above, and `slot_buf` one element of its width.
            unsafe { gos_rt_vec_push(out, slot_buf.as_ptr().cast::<u8>()) };
        }
        // String and sequence slots hold a freshly allocated c-string or vec
        // the snapshot owns, so record where they sit for `gos_rt_vec_free` to
        // release them.
        let string_slots = crate::c_abi::slot_key::slot_children(desc);
        if !string_slots.is_empty() {
            let meta = crate::c_abi::vec::intern_slot_layout(&string_slots);
            // SAFETY: `out` is the live vec made above, and `meta` its static slot-child table.
            unsafe { crate::c_abi::vec::gos_rt_vec_set_slot_children(out, meta) };
        }
        out
    })
}

/// One decoded field of an aggregate key, ordered the way the VM orders the
/// matching `MapKey` field: by value for a scalar word and byte-lexicographic
/// for a string.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SkeyField<'a> {
    /// A scalar as [`KeyOrder::rank`] places it.
    Word(u64),
    /// A 128-bit integer's bits, with a signed value's sign bit flipped so
    /// the unsigned order of the bits is the value's order.
    Wide(u128),
    Text(&'a [u8]),
    /// A sequence's elements, widened to whole words so they order by value
    /// the way the interpreter orders the same elements.
    Seq(Vec<u64>),
    /// A boxed payload's own fields, or `None` for a slot that names none.
    Boxed(Option<Vec<SkeyField<'a>>>),
    /// The fields of each element of a sequence of strings or aggregates.
    List(Vec<Vec<SkeyField<'a>>>),
}

/// Orders two stored aggregate keys field by field under `desc`.
pub(crate) fn skey_order_cmp(a: &[u8], b: &[u8], desc: &[u8]) -> std::cmp::Ordering {
    skey_order(a, desc).cmp(&skey_order(b, desc))
}

/// The fields of a stored aggregate key, which compare as the key's value does.
pub(crate) fn skey_order<'a>(key: &'a [u8], desc: &[u8]) -> Vec<SkeyField<'a>> {
    let mut cursor = 0usize;
    skey_order_at(key, &mut cursor, desc, &[])
}

/// [`skey_order`] read from `cursor`, which ends past the fields `desc`
/// describes.
fn skey_order_at<'a>(
    key: &'a [u8],
    cursor: &mut usize,
    desc: &[u8],
    enclosing: &[&[u8]],
) -> Vec<SkeyField<'a>> {
    let mut boxed = crate::c_abi::slot_key::desc_boxed(desc).into_iter();
    let slots = crate::c_abi::slot_key::desc_slots(desc);
    let mut fields = Vec::with_capacity(slots.len());
    let mut codes = slots.iter().copied();
    while let Some(code) = codes.next() {
        match code {
            b's' | b'u' | b'f' => {
                let Some(word) = key.get(*cursor..*cursor + 8) else {
                    break;
                };
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(word);
                let word = i64::from_ne_bytes(bytes);
                fields.push(SkeyField::Word(KeyOrder::of_letter(code).rank(word)));
                *cursor += 8;
            }
            // A 128-bit integer: its low word, then its high word, which
            // `i` marks signed and `n` unsigned.
            b'w' => {
                let high = codes.next();
                let Some(words) = key.get(*cursor..*cursor + 16) else {
                    break;
                };
                let mut bytes = [0u8; 16];
                bytes.copy_from_slice(words);
                let bits = u128::from_le_bytes(bytes);
                let flip = if high == Some(b'i') { 1u128 << 127 } else { 0 };
                fields.push(SkeyField::Wide(bits ^ flip));
                *cursor += 16;
            }
            b'S' => {
                let Some(len_bytes) = key.get(*cursor..*cursor + 8) else {
                    break;
                };
                let mut raw = [0u8; 8];
                raw.copy_from_slice(len_bytes);
                let len = u64::from_le_bytes(raw) as usize;
                *cursor += 8;
                let Some(text) = key.get(*cursor..*cursor + len) else {
                    break;
                };
                *cursor += len;
                fields.push(SkeyField::Text(text));
            }
            b'V' | b'U' | b'F' => {
                let Some(header) = key.get(*cursor..*cursor + 16) else {
                    break;
                };
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&header[..8]);
                let len = u64::from_le_bytes(raw) as usize;
                raw.copy_from_slice(&header[8..]);
                let stride = (u64::from_le_bytes(raw) as usize).max(1);
                *cursor += 16;
                let Some(bytes) = key.get(*cursor..*cursor + len * stride) else {
                    break;
                };
                *cursor += len * stride;
                let order = KeyOrder::of_letter(code);
                let ranks = seq_words(bytes, stride).map(|word| order.rank(word));
                fields.push(SkeyField::Seq(ranks.collect()));
            }
            b'P' => {
                let Some(leaves) = boxed.next().and_then(packed_key_leaves) else {
                    break;
                };
                for leaf in leaves {
                    let Some(word) = read_key_word(key, cursor) else {
                        break;
                    };
                    fields.push(SkeyField::Word(leaf.order.rank(word)));
                }
            }
            b'p' | b'x' => {}
            // A `Result` orders `Ok` before `Err`, then by the payload.
            b'X' => {
                let (Some(variants), Some(disc)) = (boxed.next(), read_len_word(key, cursor))
                else {
                    break;
                };
                fields.push(SkeyField::Word(disc as u64));
                let layouts = crate::c_abi::slot_key::desc_boxed(variants);
                let Some(layout) = layouts.get(disc) else {
                    break;
                };
                let payload = skey_order_at(key, cursor, layout, enclosing);
                fields.push(SkeyField::Boxed(Some(payload)));
            }
            // An enum orders by variant, then by that variant's payload.
            b'T' | b'0'..=b'9' => {
                let outer = if code == b'T' {
                    boxed.next().map(|variants| (variants, enclosing.len()))
                } else {
                    enclosing
                        .len()
                        .checked_sub(usize::from(code - b'0') + 1)
                        .map(|depth| (enclosing[depth], depth))
                };
                let (Some((variants, depth)), Some(disc)) = (outer, read_len_word(key, cursor))
                else {
                    break;
                };
                fields.push(SkeyField::Word(disc as u64));
                let layouts = crate::c_abi::slot_key::desc_boxed(variants);
                let Some(layout) = layouts.get(disc) else {
                    break;
                };
                let mut around = enclosing[..depth].to_vec();
                around.push(variants);
                let payload =
                    gossamer_coro::with_room(|| skey_order_at(key, cursor, layout, &around));
                fields.push(SkeyField::Boxed(Some(payload)));
            }
            b'E' => {
                let Some(inner) = boxed.next() else {
                    break;
                };
                let Some(len) = read_len_word(key, cursor) else {
                    break;
                };
                let items = (0..len)
                    .map(|_| skey_order_at(key, cursor, inner, enclosing))
                    .collect();
                fields.push(SkeyField::List(items));
            }
            b'B' | b'N' | b'R' => {
                let Some(inner) = boxed.next() else {
                    break;
                };
                let Some(marker) = key.get(*cursor..*cursor + 8) else {
                    break;
                };
                let present = marker.iter().any(|&b| b != 0);
                *cursor += 8;
                // A one-word `Option` orders as its carrier does: by
                // discriminant first, `Some` (0) before `None` (1).
                if code == b'N' {
                    fields.push(SkeyField::Word(u64::from(!present)));
                }
                let payload = present.then(|| skey_order_at(key, cursor, inner, enclosing));
                fields.push(SkeyField::Boxed(payload));
            }
            _ => break,
        }
    }
    fields
}

/// Reads a sequence's raw element bytes back as whole words, so two keys
/// order element by element rather than by their little-endian encoding.
fn seq_words(bytes: &[u8], stride: usize) -> impl Iterator<Item = i64> + '_ {
    bytes.chunks_exact(stride.clamp(1, 8)).map(|chunk| {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        i64::from_le_bytes(word)
    })
}

/// Decodes one stored aggregate key back into `slots`, one word per descriptor
/// entry. Returns false for a key whose bytes do not match the descriptor,
/// which cannot happen for a key this map encoded.
fn decode_skey_into(key: &[u8], desc: &[u8], slots: &mut [i64]) -> bool {
    let mut cursor = 0usize;
    decode_skey_at(key, &mut cursor, desc, slots)
}

/// [`decode_skey_into`] read from `cursor`, which ends past the fields `desc`
/// describes. A `B` slot that names a payload rebuilds it as a counted blob of
/// its own, which owns the strings and sequences decoded into it.
fn decode_skey_at(key: &[u8], cursor: &mut usize, desc: &[u8], slots: &mut [i64]) -> bool {
    let mut boxed = crate::c_abi::slot_key::desc_boxed(desc).into_iter();
    let slot_codes = crate::c_abi::slot_key::desc_slots(desc);
    for (index, &code) in slot_codes.iter().enumerate() {
        match code {
            b's' | b'u' | b'f' | b'w' | b'i' | b'n' => {
                let Some(word) = key.get(*cursor..*cursor + 8) else {
                    return false;
                };
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(word);
                slots[index] = i64::from_ne_bytes(bytes);
                *cursor += 8;
            }
            b'S' => {
                let Some(len_bytes) = key.get(*cursor..*cursor + 8) else {
                    return false;
                };
                let mut raw = [0u8; 8];
                raw.copy_from_slice(len_bytes);
                let len = u64::from_le_bytes(raw) as usize;
                *cursor += 8;
                // A zero length covers both an empty string and an absent
                // one; both rebuild as an owned empty c-string, which is the
                // representation a `String` slot always holds.
                let Some(text) = key.get(*cursor..*cursor + len) else {
                    return false;
                };
                *cursor += len;
                slots[index] = alloc_cstring(text) as usize as i64;
            }
            // A sequence key rebuilds as a fresh vec over the bytes the key
            // folded, which the renderer reads and the entry then releases.
            b'V' | b'U' | b'F' => {
                let Some(header) = key.get(*cursor..*cursor + 16) else {
                    return false;
                };
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&header[..8]);
                let len = u64::from_le_bytes(raw) as usize;
                raw.copy_from_slice(&header[8..]);
                let stride = (u64::from_le_bytes(raw) as usize).max(1);
                *cursor += 16;
                let Some(bytes) = key.get(*cursor..*cursor + len * stride) else {
                    return false;
                };
                *cursor += len * stride;
                let vec = {
                    crate::c_abi::vec::gos_rt_vec_new_typed(
                        stride as u32,
                        crate::c_abi::vec::vec_elem_kind::PRIMITIVE,
                    )
                };
                for chunk in bytes.chunks_exact(stride) {
                    // SAFETY: `vec` is the live vec made above, and `chunk` one element of its
                    // stride.
                    unsafe { crate::c_abi::vec::gos_rt_vec_push(vec, chunk.as_ptr()) };
                }
                slots[index] = vec as usize as i64;
            }
            b'P' => {
                let Some(leaves) = boxed.next().and_then(packed_key_leaves) else {
                    return false;
                };
                // The packed value spans this slot and the `p` slots after it.
                let span = 1 + slot_codes[index + 1..]
                    .iter()
                    .take_while(|&&code| code == b'p')
                    .count();
                let Some(words) = slots.get_mut(index..index + span) else {
                    return false;
                };
                words.fill(0);
                for leaf in leaves {
                    let Some(word) = read_key_word(key, cursor) else {
                        return false;
                    };
                    if !leaf.write(words, word) {
                        return false;
                    }
                }
            }
            b'p' | b'x' => {}
            b'X' => {
                let (Some(variants), Some(disc)) = (boxed.next(), read_len_word(key, cursor))
                else {
                    return false;
                };
                let layouts = crate::c_abi::slot_key::desc_boxed(variants);
                let (Some(layout), Some(payload)) =
                    (layouts.get(disc), slots.get_mut(index + 1..index + 2))
                else {
                    return false;
                };
                if !decode_skey_at(key, cursor, layout, payload) {
                    return false;
                }
                slots[index] = disc as i64;
            }
            b'E' => {
                let Some(inner) = boxed.next() else {
                    return false;
                };
                let Some(len) = read_len_word(key, cursor) else {
                    return false;
                };
                let Some(vec) = decode_skey_list(key, cursor, inner, len) else {
                    return false;
                };
                slots[index] = vec as usize as i64;
            }
            // A value of a type with `impl Drop` cannot be rebuilt from its
            // record: a copy would be a new value with a `drop` of its own.
            // An enum's node is held beside its key, not rebuilt.
            b'R' | b'T' | b'0'..=b'9' => return false,
            b'B' | b'N' => {
                let Some(inner) = boxed.next() else {
                    return false;
                };
                let Some(marker) = key.get(*cursor..*cursor + 8) else {
                    return false;
                };
                let present = marker.iter().any(|&b| b != 0);
                *cursor += 8;
                if !present {
                    slots[index] = 0;
                    continue;
                }
                let width = crate::c_abi::slot_key::desc_slots(inner).len().max(1);
                let mut payload = vec![0i64; width];
                if !decode_skey_at(key, cursor, inner, &mut payload) {
                    return false;
                }
                let meta = crate::c_abi::slot_key::boxed_blob_meta(inner);
                // SAFETY: `payload` holds `width` decoded words laid out as `meta` names, whose
                // fresh shares the blob takes over.
                let blob = unsafe {
                    crate::c_abi::rc::copy_blob::gos_rt_rc_alloc_move(
                        (width * 8) as u64,
                        meta,
                        payload.as_ptr().cast::<u8>(),
                    )
                };
                slots[index] = blob as usize as i64;
            }
            _ => return false,
        }
    }
    true
}

/// One element of a packed tuple key, as the inner descriptor of a `P` slot
/// spells it: `i` (signed) or `u` (unsigned, `bool`, `char`, a fieldless
/// enum) or `f` (a float's bits), the width in bytes, `@`, and the byte
/// offset, each leaf closed by `;`.
#[derive(Clone, Copy)]
struct PackedKeyLeaf {
    offset: usize,
    width: usize,
    order: KeyOrder,
}

impl PackedKeyLeaf {
    /// The word the leaf in the packed value at `base` widens to.
    ///
    /// # Safety
    /// `base` addresses a packed value holding this leaf.
    unsafe fn read(self, base: *const u8) -> i64 {
        // SAFETY: the leaf lies inside the packed value at `base` (contract).
        let at = unsafe { base.add(self.offset) };
        // SAFETY: `at` addresses `width` readable bytes (contract).
        unsafe {
            match (self.width, self.order != KeyOrder::Unsigned) {
                (1, true) => i64::from(at.cast::<i8>().read_unaligned()),
                (1, false) => i64::from(at.read_unaligned()),
                (2, true) => i64::from(at.cast::<i16>().read_unaligned()),
                (2, false) => i64::from(at.cast::<u16>().read_unaligned()),
                (4, true) => i64::from(at.cast::<i32>().read_unaligned()),
                (4, false) => i64::from(at.cast::<u32>().read_unaligned()),
                _ => at.cast::<i64>().read_unaligned(),
            }
        }
    }

    /// Stores `word` narrowed to this leaf into `words`, the packed value's
    /// slots; false when the leaf lies outside them.
    fn write(self, words: &mut [i64], word: i64) -> bool {
        let mut bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
        let Some(target) = bytes.get_mut(self.offset..self.offset + self.width) else {
            return false;
        };
        target.copy_from_slice(&word.to_le_bytes()[..self.width]);
        for (slot, chunk) in words.iter_mut().zip(bytes.chunks_exact(8)) {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(chunk);
            *slot = i64::from_ne_bytes(raw);
        }
        true
    }
}

/// The byte the last leaf of a `P` slot's inner descriptor ends at, or `None`
/// for a malformed one.
pub(crate) fn packed_key_end(inner: &[u8]) -> Option<u32> {
    let end = packed_key_leaves(inner)?
        .iter()
        .map(|leaf| leaf.offset + leaf.width)
        .max()?;
    u32::try_from(end).ok()
}

/// The leaves a `P` slot's inner descriptor spells, or `None` for a
/// malformed one.
fn packed_key_leaves(inner: &[u8]) -> Option<Vec<PackedKeyLeaf>> {
    inner
        .split(|&c| c == b';')
        .filter(|leaf| !leaf.is_empty())
        .map(|leaf| {
            let (&kind, rest) = leaf.split_first()?;
            let at = rest.iter().position(|&c| c == b'@')?;
            let width: usize = std::str::from_utf8(&rest[..at]).ok()?.parse().ok()?;
            let offset: usize = std::str::from_utf8(&rest[at + 1..]).ok()?.parse().ok()?;
            Some(PackedKeyLeaf {
                offset,
                width,
                order: KeyOrder::of_letter(kind),
            })
        })
        .collect()
}

/// The little-endian word at `cursor` in a stored key, advancing past it.
fn read_key_word(key: &[u8], cursor: &mut usize) -> Option<i64> {
    let bytes = key.get(*cursor..*cursor + 8)?;
    *cursor += 8;
    <[u8; 8]>::try_from(bytes).ok().map(i64::from_le_bytes)
}

/// The length word an `E` key slot opens with, advancing `cursor` past it.
fn read_len_word(key: &[u8], cursor: &mut usize) -> Option<usize> {
    usize::try_from(read_key_word(key, cursor)?.cast_unsigned()).ok()
}

/// Rebuilds the `len` elements of an `E` key slot, each laid out as `inner`
/// describes, as a fresh vec that owns the strings, sequences, and blobs
/// decoded into it.
fn decode_skey_list(
    key: &[u8],
    cursor: &mut usize,
    inner: &[u8],
    len: usize,
) -> Option<*mut crate::c_abi::GosVec> {
    use crate::c_abi::vec::vec_elem_kind;
    let slots = crate::c_abi::slot_key::desc_slots(inner);
    let width = slots.len().max(1);
    let vec = crate::c_abi::vec::gos_rt_vec_new_typed(
        crate::c_abi::slot_key::desc_elem_stride(inner) as u32,
        vec_elem_kind::PRIMITIVE,
    );
    let mut elem = vec![0i64; width];
    for _ in 0..len {
        if !decode_skey_at(key, cursor, inner, &mut elem) {
            // SAFETY: `vec` is the fresh vec built above, which nothing else holds.
            unsafe { gos_rt_vec_free(vec) };
            return None;
        }
        // SAFETY: `vec` is live and `elem` holds one element of its stride; a
        // primitive vec takes the bytes without a share of what they name.
        unsafe { gos_rt_vec_push(vec, elem.as_ptr().cast::<u8>()) };
    }
    // The decoded strings, sequences, and blobs are fresh, so the vec takes
    // them over by naming its element kind only once they are in place.
    match slots {
        [b'S'] => {
            // SAFETY: `vec` is the fresh, non-null vec built above.
            unsafe { (*vec).elem_kind = vec_elem_kind::STRING };
        }
        [b'V' | b'U' | b'F' | b'E'] => {
            // SAFETY: `vec` is the fresh, non-null vec built above.
            unsafe { (*vec).elem_kind = vec_elem_kind::VEC };
        }
        _ => {
            let children = crate::c_abi::slot_key::slot_children(inner);
            if children.is_empty() {
                // SAFETY: `vec` is the fresh, non-null vec built above.
                let header = unsafe { &mut *vec };
                header.elem_kind = crate::c_abi::vec::flat_aggregate_kind(header.elem_bytes);
            } else {
                let meta = crate::c_abi::vec::intern_slot_layout(&children);
                // SAFETY: `vec` is live and `meta` a static slot-children blob.
                unsafe { crate::c_abi::vec::gos_rt_vec_set_slot_children(vec, meta) };
            }
        }
    }
    Some(vec)
}

/// Auto-dispatch `m.keys() -> Vec<K>` based on the live map storage.
/// I64-keyed maps return a `Vec<i64>`; string-keyed maps return a
/// `Vec<*mut c_char>`. Empty Vec for empty / unknown storage shapes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_keys_vec(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_keys_vec_ordered(m, KeyOrder::Signed) }
    })
}

/// [`gos_rt_map_keys_vec`] for a map whose keys were declared `u64` /
/// `usize`, which walk in unsigned order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_keys_vec_u64(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_keys_vec_ordered(m, KeyOrder::Unsigned) }
    })
}

unsafe fn map_keys_vec_ordered(m: *const GosMap, order: KeyOrder) -> *mut GosVec {
    {
        if m.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        match &*storage {
            MapStorage::I64I64(_) | MapStorage::I64Str(_) => {
                drop(storage);
                // SAFETY: this `unsafe fn`'s caller passes `m` null or live.
                unsafe { map_keys_ordered(m, order) }
            }
            MapStorage::StrI64(_) | MapStorage::StrStr(_) | MapStorage::Bytes(_) => {
                drop(storage);
                // SAFETY: this `unsafe fn`'s caller passes `m` live; non-null, checked above.
                unsafe { gos_rt_map_keys_str(m) }
            }
            MapStorage::SkeyVal { .. } => {
                drop(storage);
                // SAFETY: this `unsafe fn`'s caller passes `m` live; non-null, checked above.
                unsafe { gos_rt_map_keys_skey(m) }
            }
            MapStorage::EkeyVal { .. } => {
                drop(storage);
                // SAFETY: this `unsafe fn`'s caller passes `m` live; non-null, checked above.
                unsafe { gos_rt_map_keys_ekey(m) }
            }
            MapStorage::Empty => gos_rt_vec_new(8),
        }
    }
}

/// Auto-dispatch `m.values() -> Vec<V>` based on the live map
/// storage. Mirrors [`gos_rt_map_keys_vec`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_values_vec(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_values_vec_ordered(m, KeyOrder::Signed) }
    })
}

/// [`gos_rt_map_values_vec`] for a map whose keys were declared `u64` /
/// `usize`: the values in unsigned key order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_values_vec_u64(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which the
        // snapshot accepts.
        unsafe { map_values_vec_ordered(m, KeyOrder::Unsigned) }
    })
}

/// The values of a map that owns `Vec` values, as a vec that owns a copy of
/// each: the snapshot is a `Vec<Vec<_>>` of its own, whose elements a write
/// through (`vals[0].push(x)`) must not reach the map's entries with.
unsafe fn owned_vec_values(m: *const GosMap, order: KeyOrder) -> *mut GosVec {
    // SAFETY: this `unsafe fn`'s caller passes `m` null or live.
    let words = unsafe { map_values_ordered(m, order) };
    // SAFETY: `words` is the snapshot just built.
    let len = unsafe { (*words).len.max(0) } as usize;
    let out =
        { crate::c_abi::vec::gos_rt_vec_with_capacity_typed(8, len as i64, vec_elem_kind::VEC) };
    for i in 0..len {
        // SAFETY: `words` holds `len` eight-byte value words.
        let word = unsafe { (*words).ptr.add(i * 8).cast::<i64>().read_unaligned() };
        // SAFETY: each value word of a `Vec`-valued map is a live `Vec`.
        let copy = unsafe { crate::c_abi::gos_rt_vec_clone(word as usize as *const GosVec) };
        // SAFETY: `out` is the live vec made above, and `copy` one 8-byte element.
        unsafe { gos_rt_vec_push(out, (&raw const copy).cast()) };
    }
    // SAFETY: `words` is the snapshot built above, owned here.
    unsafe { gos_rt_vec_free(words) };
    out
}

/// The values of a map whose word storage keeps `String` values, as a
/// `Vec<String>` holding a share of each.
unsafe fn owned_str_values(m: *const GosMap, order: KeyOrder) -> *mut GosVec {
    // SAFETY: this `unsafe fn`'s caller passes `m` null or live.
    let words = unsafe { map_values_ordered(m, order) };
    // SAFETY: `words` is the snapshot just built.
    let len = unsafe { (*words).len.max(0) } as usize;
    let out =
        crate::c_abi::vec::gos_rt_vec_with_capacity_typed(8, len as i64, vec_elem_kind::STRING);
    for i in 0..len {
        // SAFETY: `words` holds `len` eight-byte value words.
        let word = unsafe { (*words).ptr.add(i * 8).cast::<i64>().read_unaligned() };
        // SAFETY: each value word of a `String`-valued map is a live string.
        unsafe { crate::c_abi::string::gos_rt_str_retain_typed(word as usize as *const c_char) };
        // SAFETY: `out` is the live vec made above, and `word` one 8-byte element.
        unsafe { gos_rt_vec_push(out, (&raw const word).cast()) };
    }
    // SAFETY: `words` is the snapshot built above, owned here.
    unsafe { gos_rt_vec_free(words) };
    out
}

unsafe fn map_values_vec_ordered(m: *const GosMap, order: KeyOrder) -> *mut GosVec {
    {
        if m.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map`.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        match &*storage {
            MapStorage::I64I64(_)
            | MapStorage::StrI64(_)
            | MapStorage::SkeyVal { .. }
            | MapStorage::EkeyVal { .. }
                if map_value_owner(map) == MAP_VALUE_VEC =>
            {
                drop(storage);
                // SAFETY: this `unsafe fn`'s caller passes `m` null or live.
                unsafe { owned_vec_values(m, order) }
            }
            MapStorage::I64I64(_)
            | MapStorage::StrI64(_)
            | MapStorage::SkeyVal { .. }
            | MapStorage::EkeyVal { .. }
                if map_value_owner(map) == MAP_VALUE_STR =>
            {
                drop(storage);
                // SAFETY: this `unsafe fn`'s caller passes `m` null or live.
                unsafe { owned_str_values(m, order) }
            }
            MapStorage::I64I64(_) | MapStorage::StrI64(_) => {
                drop(storage);
                // SAFETY: this `unsafe fn`'s caller passes `m` null or live.
                unsafe { map_values_ordered(m, order) }
            }
            MapStorage::StrStr(_) | MapStorage::I64Str(_) | MapStorage::Bytes(_) => {
                drop(storage);
                // SAFETY: this `unsafe fn`'s caller passes `m` null or live.
                unsafe { map_values_str_ordered(m, order) }
            }
            // Struct/tuple-keyed maps store i64 values just like `I64I64`;
            // route them through the i64 snapshot so `m.values()` / `for v in
            // m.values()` see the real values instead of an empty Vec.
            MapStorage::SkeyVal { .. } | MapStorage::EkeyVal { .. } => {
                drop(storage);
                // SAFETY: this `unsafe fn`'s caller passes `m` null or live.
                unsafe { map_values_ordered(m, order) }
            }
            MapStorage::Empty => gos_rt_vec_new(8),
        }
    }
}

/// `m.pop(k) -> Option<V>` for an i64-keyed map. Removes the entry
/// at `k` if present and returns the previous value as Some;
/// returns None otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_pop_i64(m: *mut GosMap, key: i64) -> i128 {
    ffi_entry!({
        if m.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        let popped: Option<i64> = match &mut *storage {
            MapStorage::I64I64(inner) => inner.remove(&key),
            MapStorage::I64Str(inner) => inner.remove(&key).map(|bs| {
                let cstr = alloc_cstring(&bs);
                cstr as i64
            }),
            _ => None,
        };
        if popped.is_some() {
            map.len_cache.set(map.len_cache.get().saturating_sub(1));
        }
        match popped {
            Some(v) => gos_rt_result_new(0, v),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `m.pop(k) -> Option<V>` for a string-keyed map. The key is a
/// c-string pointer; the returned Option payload is the
/// raw 8-byte previous value (i64 directly for `StrI64`,
/// `*mut c_char` cast to i64 for `StrStr`).
unsafe fn map_pop_str_impl(m: *mut GosMap, key: *const c_char) -> i128 {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Map` not otherwise accessed during the call.
        let map = unsafe { &*m };
        // SAFETY: this `unsafe fn`'s caller passes `key` live; non-null, checked above.
        let key_bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        let mut storage = map.storage.lock();
        let popped: Option<i64> = match &mut *storage {
            MapStorage::StrI64(inner) => inner.remove(ByteKeyRef::new(key_bytes)),
            MapStorage::StrStr(inner) | MapStorage::Bytes(inner) => {
                inner.remove(ByteKeyRef::new(key_bytes)).map(|bs| {
                    let cstr = alloc_cstring(&bs);
                    cstr as i64
                })
            }
            _ => None,
        };
        if popped.is_some() {
            map.len_cache.set(map.len_cache.get().saturating_sub(1));
        }
        match popped {
            Some(v) => gos_rt_result_new(0, v),
            None => gos_rt_result_new(1, 0),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_pop_str(m: *mut GosMap, key: *const c_char) -> i128 {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `map_pop_str_impl` accepts.
    unsafe { map_pop_str_impl(m, key) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_pop_typed_str(m: *mut GosMap, key: *const c_char) -> i128 {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `map_pop_str_impl` accepts.
    unsafe { map_pop_str_impl(m, key) }
}

/// `m.pop(k) -> Option<V>` for a struct / tuple-keyed map. Content-hashes
/// the key via `build_skey`, removes the slot, and returns the previous
/// value in the `gos_rt_result_new` i128 layout (0 = Some, 1 = None),
/// matching [`gos_rt_map_pop_i64`]. The popped value's share transfers to
/// the caller, so no blob release fires here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_pop_skey(
    m: *mut GosMap,
    key: *const u8,
    desc: *const c_char,
) -> i128 {
    ffi_entry!({
        let none = gos_rt_result_new(1, 0);
        // SAFETY: `m`, `key`, `desc` are this shim's arguments, live for the call (C-ABI
        // contract) or null, which `skey_bytes` accepts.
        let Some(k) = (unsafe { skey_bytes(m, key, desc) }) else {
            return none;
        };
        if m.is_null() {
            return none;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let mut storage = map.storage.lock();
        let key_slots = map.keys_are_slots();
        let popped: Option<i64> = match &mut *storage {
            MapStorage::SkeyVal { entries, desc } => {
                let removed = entries.remove_entry(ByteKeyRef::new(k.as_slice()));
                if let Some((stored, _)) = &removed
                    && key_slots
                {
                    // SAFETY: the key the map held owns a share of each word
                    // its slots name, which its removal gives back.
                    unsafe {
                        crate::c_abi::slot_key::release_slots(stored.as_slice(), Some(desc), false);
                    }
                }
                removed.map(|(_, value)| value)
            }
            _ => None,
        };
        if popped.is_some() {
            map.len_cache.set(map.len_cache.get().saturating_sub(1));
        }
        match popped {
            Some(v) => gos_rt_result_new(0, v),
            None => none,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_remove(m: *mut GosMap, key: *const u8) -> i32 {
    ffi_entry!({
        if m.is_null() || key.is_null() {
            return 0;
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        // SAFETY: `key` is this shim's 8-byte key argument (C-ABI contract).
        let k = unsafe { std::slice::from_raw_parts(key, 8) };
        let mut storage = map.storage.lock();
        let removed = match &mut *storage {
            MapStorage::Bytes(inner) => inner.remove(ByteKeyRef::new(k)).is_some(),
            _ => false,
        };
        if removed {
            map.len_cache.add(-1);
            1
        } else {
            0
        }
    })
}

/// Inserts into an i64-keyed, word-valued map and returns the previous value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_i64_i64_opt(m: *mut GosMap, key: i64, val: i64) -> i128 {
    // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract).
    let previous = unsafe { owned_previous(m, gos_rt_map_get_i64_opt(m, key)) };
    // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract).
    unsafe { gos_rt_map_insert_i64_i64(m, key, val) };
    previous
}

/// Inserts into a string-keyed, word-valued map and returns the previous value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_str_i64_opt(
    m: *mut GosMap,
    key: *const c_char,
    val: i64,
) -> i128 {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `gos_rt_map_get_str_opt` accepts.
    let previous = unsafe { owned_previous(m, gos_rt_map_get_str_opt(m, key)) };
    // SAFETY: `m` and `key` are this shim's arguments, each null or live, and `key` arrives as a
    // consuming-call argument (C-ABI contract).
    unsafe { gos_rt_map_insert_str_i64(m, key, val) };
    previous
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_typed_str_i64_opt(
    m: *mut GosMap,
    key: *const c_char,
    val: i64,
) -> i128 {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `map_get_str_opt_impl` accepts.
    let previous = unsafe { owned_previous(m, map_get_str_opt_impl(m, key)) };
    // SAFETY: `m` and `key` are this shim's arguments, each null or live, and `key` arrives as a
    // consuming-call argument (C-ABI contract).
    unsafe { map_insert_str_i64_impl(m, key, val, true) };
    previous
}

/// Inserts into an i64-keyed string map and returns the previous value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_i64_str_opt(
    m: *mut GosMap,
    key: i64,
    val: *const c_char,
) -> i128 {
    // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract).
    let previous = unsafe { owned_previous(m, gos_rt_map_get_i64_opt(m, key)) };
    // SAFETY: `m` and `val` are this shim's arguments, each null or live, and `val` arrives as a
    // consuming-call argument (C-ABI contract).
    unsafe { gos_rt_map_insert_i64_str(m, key, val) };
    previous
}

/// Inserts into a string-keyed string map and returns the previous value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_str_str_opt(
    m: *mut GosMap,
    key: *const c_char,
    val: *const c_char,
) -> i128 {
    // SAFETY: `m`, `key` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `gos_rt_map_get_str_opt` accepts.
    let previous = unsafe { owned_previous(m, gos_rt_map_get_str_opt(m, key)) };
    // SAFETY: `m`, `key`, `val` are this shim's arguments, live for the call (C-ABI contract) or
    // null, which `gos_rt_map_insert_str_str` accepts.
    unsafe { gos_rt_map_insert_str_str(m, key, val) };
    previous
}

/// Inserts into an aggregate-keyed map and returns the previous value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_skey_opt(
    m: *mut GosMap,
    key: *const u8,
    desc: *const c_char,
    val: i64,
) -> i128 {
    // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
    // contract).
    let previous = unsafe { owned_previous(m, gos_rt_map_get_skey_opt(m, key, desc)) };
    // SAFETY: `m`, `key`, and `desc` are this shim's arguments, and `key` arrives as a
    // consuming-call argument (C-ABI contract).
    unsafe { gos_rt_map_insert_skey(m, key, desc, val) };
    previous
}

/// The value stored under an aggregate key, or `default` when the slot is
/// absent. Read-only: an absent key stays absent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_or_skey(
    m: *const GosMap,
    key: *const u8,
    desc: *const c_char,
    default: i64,
) -> i64 {
    ffi_entry!({
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        unsafe { skey_lookup(m, key, desc) }.unwrap_or(default)
    })
}

/// The value stored under an aggregate key, inserting `default` first when
/// the slot is absent, so the caller always sees a value that is in the map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_or_insert_skey(
    m: *mut GosMap,
    key: *const u8,
    desc: *const c_char,
    default: i64,
) -> i64 {
    ffi_entry!({
        // The key and the value arrive as moved shares: the key is folded into
        // the entry's own bytes either way, and the value share becomes the
        // entry's when the key is absent.
        // SAFETY: `m` is non-null (checked first) and this shim's live `Map` argument (C-ABI
        // contract).
        let copies = !m.is_null() && owner_copies_on_share(map_value_owner(unsafe { &*m }));
        // The value found is the caller's to write in place, so the map takes a
        // table of its own first.
        if !m.is_null() {
            // SAFETY: `m` is non-null (checked above) and this shim's live `Map` argument.
            own_table(unsafe { &*m });
        }
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        if let Some(found) = unsafe { skey_lookup(m, key, desc) } {
            if !m.is_null() && default != found && !copies {
                // SAFETY: `m` is non-null (checked above) and live (C-ABI contract).
                let map = unsafe { &*m };
                if map_has_owned_values(map) {
                    // SAFETY: `default` is a value the map held a share of, which it gives back
                    // here.
                    unsafe { release_owned_value(map, default) };
                }
            }
            // SAFETY: `key` arrived as a consuming-call argument laid out as `desc` describes
            // (C-ABI contract).
            unsafe { consume_moved_skey(key, desc) };
            return found;
        }
        // A table value arrives as the caller's own, which the caller frees,
        // so the entry keeps a copy.
        let stored = if copies {
            // SAFETY: `default` is a value of the map's value class; this takes the map's own
            // share of it.
            unsafe { share_owned_value(&*m, default) }
        } else {
            default
        };
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments; `stored` already carries the
        // map's share.
        unsafe { insert_skey_entry(m, key, desc, stored, false) };
        // SAFETY: `key` arrived as a consuming-call argument laid out as `desc` describes (C-ABI
        // contract).
        unsafe { consume_moved_skey(key, desc) };
        stored
    })
}

/// Adds `by` to the counter stored under an aggregate key, treating an absent
/// slot as zero, and returns the new total.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_inc_skey(
    m: *mut GosMap,
    key: *const u8,
    desc: *const c_char,
    by: i64,
) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        let count = unsafe { skey_lookup(m, key, desc) }.unwrap_or(0);
        let next = counter_sum(count, by, i64::MIN, i64::MAX);
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        unsafe { insert_skey_entry(m, key, desc, next, true) };
        next
    })
}

/// Canonical bytes of an enum node: its discriminant followed by each payload
/// field in declaration order, recursing into nested nodes of the same enum.
/// Two equal-valued nodes at distinct allocations encode identically, which is
/// what makes an enum key hash by value the way the VM does.
///
/// `desc` is the same blob [`gos_rt_enum_struct_eq`] walks: `[num_variants]`
/// then, per variant, `[num_fields, kind_0, ..]`. Returns `None` for a shape
/// the walk cannot encode, which leaves the caller on pointer identity.
/// The canonical by-value key of an enum node: its discriminant and payload,
/// so two equal-valued nodes at distinct allocations key one slot. Shared with
/// the set family, which keys its enum elements the same way.
///
/// # Safety
/// `node` is an enum node and `desc` its variant-layout descriptor.
pub(crate) unsafe fn enum_canonical_key(node: *mut u8, desc: *const i64) -> Option<Vec<u8>> {
    // SAFETY: this `unsafe fn`'s caller passes `node` and `desc` as a live enum node and its
    // descriptor.
    unsafe { enum_canonical_bytes(node, desc) }
}

unsafe fn enum_canonical_bytes(node: *mut u8, desc: *const i64) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(16);
    // SAFETY: this `unsafe fn`'s caller passes `node` and `desc` as a live enum node and its
    // descriptor.
    unsafe { append_enum_canonical(node, desc, &mut out) }.then_some(out)
}

/// Appends a string word's content so that encodings compare as the strings
/// do: its bytes, each NUL followed by `0xff`, then two NULs. A null word is
/// the empty string.
///
/// # Safety
/// `word` is null or a live string body.
unsafe fn append_string_canonical(word: i64, out: &mut Vec<u8>) {
    let sptr: *const c_char = std::ptr::with_exposed_provenance(word as usize);
    if !sptr.is_null() {
        // SAFETY: `sptr` is non-null and a live string body (this `unsafe fn`'s caller).
        let mut rest = unsafe { crate::c_abi::gos_str_arg_bytes(sptr) };
        while let Some(at) = memchr::memchr(0, rest) {
            out.extend_from_slice(&rest[..=at]);
            out.push(0xff);
            rest = &rest[at + 1..];
        }
        out.extend_from_slice(rest);
    }
    out.extend_from_slice(&[0, 0]);
}

/// Appends a word so that encodings compare as the values do.
fn append_word_canonical(word: i64, order: KeyOrder, out: &mut Vec<u8>) {
    out.extend_from_slice(&order.rank(word).to_be_bytes());
}

/// Precedes each element of a sequence, and ends it: a sequence that runs out
/// first is the lesser.
const SEQ_ELEMENT: u8 = 1;
const SEQ_END: u8 = 0;

unsafe fn append_enum_canonical(node: *mut u8, desc: *const i64, out: &mut Vec<u8>) -> bool {
    // A key nests as deep as the program built it.
    // SAFETY: this `unsafe fn`'s contract, handed on unchanged.
    gossamer_coro::with_room(|| unsafe { append_enum_canonical_in_place(node, desc, out) })
}

/// [`append_enum_canonical`] on the stack it is called on.
///
/// # Safety
///
/// As [`append_enum_canonical`].
unsafe fn append_enum_canonical_in_place(
    node: *mut u8,
    desc: *const i64,
    out: &mut Vec<u8>,
) -> bool {
    let raw = node as usize;
    let base = crate::c_abi::rc::untag_rc(node);
    if desc.is_null() {
        return false;
    }
    if base.is_null() {
        // A payload-less variant is a tagged null pointer: the discriminant
        // lives in the tag bits and is the whole key, so two such variants
        // encode distinctly and sort by their own order.
        out.push(((raw & 7) >> 1) as u8);
        return true;
    }
    // Discriminant: a small heap enum tags it into the pointer's low bits
    // (`base | (disc << 1)`); a larger one keeps it in the RcHeader byte at
    // payload-3. Mirrors `gos_rt_enum_struct_eq`.
    let tag = raw & 7;
    let disc = if tag != 0 {
        (tag >> 1) as u8
    } else {
        // SAFETY: an untagged node carries its discriminant in the header byte three below the
        // payload.
        unsafe { *base.sub(3) }
    };
    // SAFETY: `desc` is non-null (checked above) and, per this `unsafe fn`'s caller, the enum's
    // descriptor table, which the variant and field counts it records keep this read inside.
    let num_variants = unsafe { *desc };
    if i64::from(disc) >= num_variants {
        return false;
    }
    out.push(disc);
    let mut idx = 1usize;
    for _ in 0..disc {
        // SAFETY: `desc` is non-null (checked above) and, per this `unsafe fn`'s caller, the
        // enum's descriptor table, which the variant and field counts it records keep this read
        // inside.
        let nf = unsafe { *desc.add(idx) }.max(0);
        idx += 1 + nf as usize;
    }
    // SAFETY: `desc` is non-null (checked above) and, per this `unsafe fn`'s caller, the enum's
    // descriptor table, which the variant and field counts it records keep this read inside.
    let nf = unsafe { *desc.add(idx) }.max(0);
    idx += 1;
    for f in 0..nf {
        // SAFETY: `desc` is non-null (checked above) and, per this `unsafe fn`'s caller, the
        // enum's descriptor table, which the variant and field counts it records keep this read
        // inside.
        let kind = unsafe { *desc.add(idx + f as usize) };
        // SAFETY: `f` is below the variant's field count, inside the node's payload.
        let word = unsafe { *(base as *const i64).add(f as usize) };
        match kind {
            // A `String` field folds by content, like the `'S'` slot of an
            // aggregate key.
            2 => {
                // SAFETY: a field of kind 2 is null or a live string body.
                unsafe { append_string_canonical(word, out) };
            }
            3 => {
                // SAFETY: a field of kind 3 is a nested node of the same descriptor.
                if !unsafe { append_enum_canonical(word as *mut u8, desc, out) } {
                    return false;
                }
            }
            // A `Vec` field folds each element by content, marked off from its end.
            4 | 5 => {
                let vec = word as *const crate::c_abi::GosVec;
                let len = if vec.is_null() {
                    0
                } else {
                    // SAFETY: a field of kind 4 or 5 is null or a live `Vec`.
                    unsafe { (*vec).len }
                };
                for i in 0..len {
                    out.push(SEQ_ELEMENT);
                    if kind == 4 {
                        // SAFETY: `i` is below the vec's length; the element is a node of `desc`.
                        let node = unsafe { crate::c_abi::vec::vec_elem_load_i64(&*vec, i) };
                        // SAFETY: the element is a node of the same descriptor.
                        if !unsafe { append_enum_canonical(node as *mut u8, desc, out) } {
                            return false;
                        }
                        continue;
                    }
                    // SAFETY: `i` is below the vec's length; the element is a
                    // 16-byte `(String, node)` pair.
                    let pair = unsafe { gos_rt_vec_get_ptr(vec, i) };
                    if pair.is_null() {
                        return false;
                    }
                    // SAFETY: `pair` addresses a 16-byte pair element.
                    let (text, node) = unsafe {
                        (
                            pair.cast::<i64>().read_unaligned(),
                            pair.add(8).cast::<i64>().read_unaligned(),
                        )
                    };
                    // SAFETY: the first word is null or a live string body.
                    unsafe { append_string_canonical(text, out) };
                    // SAFETY: the second word is a node of the same descriptor.
                    if !unsafe { append_enum_canonical(node as *mut u8, desc, out) } {
                        return false;
                    }
                }
                out.push(SEQ_END);
            }
            6..=8 => {
                // SAFETY: a field of kind 6, 7, or 8 is null or a live `Vec` of that kind's
                // scalars.
                let words = unsafe { crate::c_abi::desc_format::vec_field_words(word) };
                for w in words {
                    out.push(SEQ_ELEMENT);
                    if kind == 7 {
                        // SAFETY: each element is null or a live string body.
                        unsafe { append_string_canonical(w, out) };
                    } else {
                        let order = if kind == 8 {
                            KeyOrder::Float
                        } else {
                            KeyOrder::Signed
                        };
                        append_word_canonical(w, order, out);
                    }
                }
                out.push(SEQ_END);
            }
            1 => append_word_canonical(word, KeyOrder::Float, out),
            _ => append_word_canonical(word, KeyOrder::Signed, out),
        }
    }
    true
}

/// Runs `f` with the enum-key entry table, installing it when the map is
/// still empty. Returns `None` when the map holds some other storage shape.
unsafe fn with_ekey_entries<R>(
    m: *mut GosMap,
    install: bool,
    f: impl FnOnce(&mut Table<ByteKey, EnumEntry>, &mut i64) -> R,
) -> Option<R> {
    if m.is_null() {
        return None;
    }
    // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Map`
    // not otherwise accessed during the call.
    let map = unsafe { &*m };
    let mut storage = map.storage.lock();
    if install && matches!(*storage, MapStorage::Empty) {
        *storage = MapStorage::EkeyVal {
            entries: Table::for_order(map.byte_order()),
        };
    }
    let MapStorage::EkeyVal { entries } = &mut *storage else {
        return None;
    };
    let mut len = map.len_cache.get();
    let out = f(entries, &mut len);
    map.len_cache.set(len);
    Some(out)
}

/// Inserts under an enum key, retaining the node so the map can hand the same
/// value back from a snapshot. Returns the previous value word, if the key was
/// already present.
unsafe fn ekey_insert(m: *mut GosMap, key: *mut u8, desc: *const i64, val: i64) -> Option<i64> {
    // SAFETY: this `unsafe fn`'s caller passes `m`, `key`, and `desc` null or live.
    let bytes = unsafe { ekey_bytes(m, key, desc) }?;
    // SAFETY: this `unsafe fn`'s caller passes `m` null or live, which `with_ekey_entries`
    // accepts, and `key` a live node, whose share the entry takes.
    unsafe {
        with_ekey_entries(m, true, |entries, len| {
            // An equal key already stored stays, and so does the node it
            // names, which an ordered table's key is: only the value changes.
            if let Some(entry) = entries.get_mut(ByteKeyRef::new(bytes.as_slice())) {
                return Some(std::mem::replace(&mut entry.value, val));
            }
            crate::c_abi::rc::gos_rt_rc_retain(key);
            entries.insert(
                bytes.into(),
                EnumEntry {
                    value: val,
                    key_node: key,
                },
            );
            *len += 1;
            None
        })
        .flatten()
    }
}

/// The value word stored under an enum key, or `None` when absent.
unsafe fn ekey_lookup(m: *const GosMap, key: *mut u8, desc: *const i64) -> Option<i64> {
    // SAFETY: this `unsafe fn`'s caller passes `m`, `key`, and `desc` null or live.
    let bytes = unsafe { ekey_bytes(m, key, desc) }?;
    if m.is_null() {
        return None;
    }
    // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Map`.
    let map = unsafe { &*m };
    let storage = map.storage.read();
    let MapStorage::EkeyVal { entries } = &*storage else {
        return None;
    };
    entries
        .get(ByteKeyRef::new(bytes.as_slice()))
        .map(|e| e.value)
}

/// `m.insert(k, v)` for an enum-keyed map, returning `Option<V>` in the
/// `gos_rt_result_new` layout (0 = Some, 1 = None).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_insert_ekey_opt(
    m: *mut GosMap,
    key: *mut u8,
    desc: *const i64,
    val: i64,
) -> i128 {
    ffi_entry!({
        // An owning map keeps a share of the stored value, and a replaced value
        // leaves with the share the entry held, so the caller owns what comes
        // back - including the stored value itself when it is inserted again.
        let val = if m.is_null() {
            val
        } else {
            // SAFETY: `val` is a value of the map's value class; this takes the map's own share
            // of it.
            unsafe { share_owned_value(&*m, val) }
        };
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        let previous = unsafe { ekey_insert(m, key, desc, val) };
        // The entry took its own share of the key node; the caller's moved
        // share goes back.
        // SAFETY: `key` arrived as a consuming-call argument; the entry took its own share.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(key) };
        match previous {
            Some(prev) => gos_rt_result_new(0, prev),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `m.get(k) -> Option<V>` for an enum-keyed map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_ekey_opt(
    m: *const GosMap,
    key: *mut u8,
    desc: *const i64,
) -> i128 {
    ffi_entry!({
        // The caller's option holder receives a share of its own, as every
        // other key shape's `get` gives it.
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        match unsafe { ekey_lookup(m, key, desc) } {
            // SAFETY: `m` is live (the lookup found an entry), and `v` a value the map owns.
            Some(v) => unsafe { gos_rt_result_new(0, lend_owned_value(&*m, v)) },
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `m.contains_key(k)` for an enum-keyed map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_contains_ekey(
    m: *const GosMap,
    key: *mut u8,
    desc: *const i64,
) -> bool {
    // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
    // contract).
    ffi_entry!({ unsafe { ekey_lookup(m, key, desc) }.is_some() })
}

/// `m.pop(k)` / `m.remove(k)` for an enum-keyed map, returning `Option<V>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_pop_ekey(
    m: *mut GosMap,
    key: *mut u8,
    desc: *const i64,
) -> i128 {
    ffi_entry!({
        let none = gos_rt_result_new(1, 0);
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        let Some(bytes) = (unsafe { ekey_bytes(m, key, desc) }) else {
            return none;
        };
        // SAFETY: `m` is this shim's `Map` argument, null or live (C-ABI contract), which
        // `with_ekey_entries` accepts; each removed entry's key-node share is given back once.
        let popped = unsafe {
            with_ekey_entries(m, false, |entries, len| {
                entries
                    .remove(ByteKeyRef::new(bytes.as_slice()))
                    .inspect(|entry| {
                        *len = len.saturating_sub(1);
                        crate::c_abi::rc::gos_rt_rc_release(entry.key_node);
                    })
            })
        };
        match popped.flatten() {
            Some(entry) => gos_rt_result_new(0, entry.value),
            None => none,
        }
    })
}

/// `m.get_or(k, default)` for an enum-keyed map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_get_or_ekey(
    m: *const GosMap,
    key: *mut u8,
    desc: *const i64,
    default: i64,
) -> i64 {
    ffi_entry!({
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        unsafe { ekey_lookup(m, key, desc) }.unwrap_or(default)
    })
}

/// `m.or_insert(k, default)` for an enum-keyed map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_or_insert_ekey(
    m: *mut GosMap,
    key: *mut u8,
    desc: *const i64,
    default: i64,
) -> i64 {
    ffi_entry!({
        // The key node and the value arrive as moved shares. The entry takes a
        // key share of its own, and keeps the value share only when the key is
        // absent.
        // SAFETY: `m` is non-null (checked first) and this shim's live `Map` argument (C-ABI
        // contract).
        let copies = !m.is_null() && owner_copies_on_share(map_value_owner(unsafe { &*m }));
        // The value found is the caller's to write in place, so the map takes a
        // table of its own first.
        if !m.is_null() {
            // SAFETY: `m` is non-null (checked above) and this shim's live `Map` argument.
            own_table(unsafe { &*m });
        }
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        if let Some(found) = unsafe { ekey_lookup(m, key, desc) } {
            if !m.is_null() && default != found && !copies {
                // SAFETY: `m` is non-null (checked above) and live (C-ABI contract).
                let map = unsafe { &*m };
                if map_has_owned_values(map) {
                    // SAFETY: `default` is a value the map held a share of, which it gives back
                    // here.
                    unsafe { release_owned_value(map, default) };
                }
            }
            // SAFETY: `key` arrived as a consuming-call argument, whose share this gives back.
            unsafe { crate::c_abi::rc::gos_rt_rc_release(key) };
            return found;
        }
        // A table value arrives as the caller's own, which the caller frees,
        // so the entry keeps a copy.
        let stored = if copies {
            // SAFETY: `default` is a value of the map's value class; this takes the map's own
            // share of it.
            unsafe { share_owned_value(&*m, default) }
        } else {
            default
        };
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments; `stored` already carries the
        // map's share.
        unsafe { ekey_insert(m, key, desc, stored) };
        // SAFETY: `key` arrived as a consuming-call argument; the entry took its own share.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(key) };
        stored
    })
}

/// `m.inc(k, by)` for an enum-keyed map; an absent slot counts as zero.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_map_inc_ekey(
    m: *mut GosMap,
    key: *mut u8,
    desc: *const i64,
    by: i64,
) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        let count = unsafe { ekey_lookup(m, key, desc) }.unwrap_or(0);
        let next = counter_sum(count, by, i64::MIN, i64::MAX);
        // SAFETY: `m`, `key`, and `desc` are this shim's arguments, each null or live (C-ABI
        // contract).
        unsafe { ekey_insert(m, key, desc, next) };
        next
    })
}

/// Snapshots an enum-keyed map's keys as a `GosVec` of node pointers, in
/// canonical-key order so `keys()`, `values()`, and `iter()` agree.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_map_keys_ekey(m: *const GosMap) -> *mut GosVec {
    ffi_entry!({
        if m.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
        let map = unsafe { &*m };
        let storage = map.storage.read();
        let MapStorage::EkeyVal { entries } = &*storage else {
            return gos_rt_vec_new(8);
        };
        let mut rows: Vec<(&[u8], *mut u8)> = entries
            .iter()
            .map(|(k, e)| (k.as_slice(), e.key_node))
            .collect::<Vec<_>>();
        if !entries.is_ordered() {
            rows.sort_by(|a, b| a.0.cmp(b.0));
        }
        let out = {
            crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
                8,
                rows.len() as i64,
                vec_elem_kind::RC_ENUM,
            )
        };
        for (_, node) in rows {
            // The snapshot hands out its own share of each node.
            // SAFETY: `node` is a key node the map holds a share of.
            unsafe { crate::c_abi::rc::gos_rt_rc_retain(node) };
            let word = node as i64;
            // SAFETY: `out` is the live vec made above, and `word` one 8-byte element.
            unsafe { gos_rt_vec_push(out, std::ptr::addr_of!(word).cast::<u8>()) };
        }
        out
    })
}

/// The raw value word stored under an aggregate key, or `None` when absent.
unsafe fn skey_lookup(m: *const GosMap, key: *const u8, desc: *const c_char) -> Option<i64> {
    // SAFETY: this `unsafe fn`'s caller passes `m`, `key`, `desc` live or null, which
    // `skey_bytes` accepts.
    let k = unsafe { skey_bytes(m, key, desc) }?;
    if m.is_null() {
        return None;
    }
    // SAFETY: `m` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Map`.
    let map = unsafe { &*m };
    let storage = map.storage.read();
    match &*storage {
        MapStorage::SkeyVal { entries, .. } => entries.get(ByteKeyRef::new(k.as_slice())).copied(),
        _ => None,
    }
}

#[cfg(test)]
mod map_iter_tests {
    use super::*;
    use std::ffi::CStr;

    unsafe fn formatted_map(map: *const GosMap) -> String {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let rendered = unsafe { gos_rt_map_format(map) };
        assert!(!rendered.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let text = unsafe { CStr::from_ptr(rendered) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::gos_rt_str_free(rendered) };
        text
    }

    #[test]
    fn map_format_quotes_and_sorts_string_keys() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let map = gos_rt_map_new(8, 8);
            gos_rt_map_insert_str_i64(map, crate::c_abi::string::test_gos_str("zebra"), 1);
            gos_rt_map_insert_str_i64(map, crate::c_abi::string::test_gos_str("apple"), 2);
            gos_rt_map_insert_str_i64(map, crate::c_abi::string::test_gos_str("mango"), 3);

            assert_eq!(
                formatted_map(map),
                r#"{"apple": 2, "mango": 3, "zebra": 1}"#
            );
            gos_rt_map_free(map);
        }
    }

    #[test]
    fn a_descriptor_renders_string_values_of_word_and_string_keyed_maps() {
        // The key descriptor, then the value descriptor.
        let render = |map: *const GosMap, key: u8| {
            let stream = [key, 5];
            // SAFETY: `map` is null or a live map, and the stream holds a leaf tag for each side.
            let text =
                unsafe { map_format_desc_stream(map, DescStream::bare(stream.as_ptr()), 0, 1) };
            // SAFETY: `text` is the fresh string the formatter answered.
            let answer = unsafe { crate::c_abi::gos_str_arg_lossy(text) }.into_owned();
            // SAFETY: `text` is owned here and read for the last time above.
            unsafe { crate::c_abi::string::gos_rt_str_free(text) };
            answer
        };
        // SAFETY: every pointer argument is a value this test built above and still holds live.
        unsafe {
            let by_name = gos_rt_map_new(8, 8);
            for (key, value) in [("b", "two"), ("a", "one")] {
                gos_rt_map_insert_str_str(
                    by_name,
                    crate::c_abi::string::test_gos_str(key),
                    crate::c_abi::string::test_gos_str(value),
                );
            }
            assert_eq!(render(by_name, 5), r#"{"a": "one", "b": "two"}"#);
            gos_rt_map_free(by_name);

            let by_number = gos_rt_map_new(8, 8);
            for (key, value) in [(2, "two"), (-1, "minus")] {
                gos_rt_map_insert_i64_str(
                    by_number,
                    key,
                    crate::c_abi::string::test_gos_str(value),
                );
            }
            assert_eq!(render(by_number, 0), r#"{-1: "minus", 2: "two"}"#);
            assert_eq!(
                render(by_number, 1),
                r#"{2: "two", 18446744073709551615: "minus"}"#
            );
            gos_rt_map_free(by_number);
        }
        assert_eq!(render(std::ptr::null(), 0), "{}");
    }

    #[test]
    fn map_keys_i64_snapshots_inserted_keys() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let m = gos_rt_map_new(8, 8);
            gos_rt_map_insert_i64_i64(m, 1, 100);
            gos_rt_map_insert_i64_i64(m, 2, 200);
            gos_rt_map_insert_i64_i64(m, 3, 50);
            assert_eq!(gos_rt_map_len(m), 3);
            let v = gos_rt_map_keys_i64(m);
            assert_eq!(gos_rt_vec_len(v), 3);
            let mut keys: Vec<i64> = (0..gos_rt_vec_len(v))
                .map(|i| {
                    let p = gos_rt_vec_get_ptr(v, i);
                    (p as *const i64).read_unaligned()
                })
                .collect();
            keys.sort_unstable();
            assert_eq!(keys, vec![1, 2, 3]);
        }
    }

    #[test]
    fn typed_capacity_constructor_preserves_string_key_layout() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let m = gos_rt_map_new_with_capacity_typed(1, 0, 8);
            // `insert` takes ownership of the key, so the lookup needs its own.
            gos_rt_map_insert_str_i64(m, crate::c_abi::string::test_gos_str("alpha"), 7);
            assert_eq!(gos_rt_map_len(m), 1);
            let probe = crate::c_abi::string::test_gos_str("alpha");
            assert_eq!(gos_rt_map_get_or_str_i64(m, probe, -1), 7);
            gos_rt_map_free(m);
        }
    }

    #[test]
    fn sorted_by_byte_key_matches_slice_order_above_and_below_the_radix_threshold() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for count in [
            0usize,
            1,
            7,
            RADIX_SORT_MIN_ROWS,
            RADIX_SORT_MIN_ROWS + 1,
            3000,
        ] {
            let mut keys: Vec<Vec<u8>> = (0..count)
                .map(|i| {
                    let len = (next() % 12) as usize;
                    let mut key: Vec<u8> = (0..len)
                        .map(|_| b"ab\0\xff"[(next() % 4) as usize])
                        .collect();
                    key.extend_from_slice(&(i as u32).to_be_bytes()[..(i % 3)]);
                    key
                })
                .collect();
            keys.sort();
            keys.dedup();
            let mut shuffled = keys.clone();
            for i in (1..shuffled.len()).rev() {
                shuffled.swap(i, (next() % (i as u64 + 1)) as usize);
            }
            let sorted = sorted_by_byte_key(shuffled.iter().map(|k| (k.as_slice(), ())));
            let got: Vec<&[u8]> = sorted.iter().map(|row| row.1).collect();
            let want: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
            assert_eq!(got, want, "{count} keys");
        }
    }

    #[test]
    fn entries_into_writes_string_keyed_pairs_in_key_order() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let m = gos_rt_map_new(0, 0);
            for (key, value) in [("pear", 3), ("apple", 1), ("fig", 2)] {
                gos_rt_map_insert_str_i64(m, crate::c_abi::string::test_gos_str(key), value);
            }
            let out = crate::c_abi::vec::gos_rt_vec_new_typed(16, vec_elem_kind::PRIMITIVE);
            gos_rt_map_entries_into(m, out);
            assert_eq!(gos_rt_vec_len(out), 3);
            let slots = std::slice::from_raw_parts((*out).ptr.as_ptr().cast::<[i64; 2]>(), 3);
            let rows: Vec<(String, i64)> = slots
                .iter()
                .map(|[k, v]| {
                    let text = CStr::from_ptr(*k as usize as *const c_char);
                    (text.to_string_lossy().into_owned(), *v)
                })
                .collect();
            assert_eq!(
                rows,
                vec![
                    ("apple".to_string(), 1),
                    ("fig".to_string(), 2),
                    ("pear".to_string(), 3)
                ]
            );
            for [k, _] in slots {
                crate::c_abi::string::gos_rt_str_free(*k as usize as *mut c_char);
            }
            gos_rt_vec_free(out);
            gos_rt_map_free(m);
        }
    }
}

#[cfg(test)]
mod miri_core_tests {
    use super::*;
    use crate::c_abi::string::test_gos_str;

    #[test]
    fn integer_keys_survive_growth_and_removal() {
        let m = gos_rt_map_new(8, 8);
        for k in 0..300i64 {
            // SAFETY: `m` is the live map made above.
            unsafe { gos_rt_map_insert_i64_i64(m, k * 7, k) };
        }
        for k in (0..300i64).step_by(3) {
            // SAFETY: `m` is the live map made above.
            unsafe { gos_rt_map_remove_i64(m, k * 7) };
        }
        // SAFETY: `m` is the live map made above.
        assert_eq!(unsafe { gos_rt_map_len(m) }, 200);
        for k in 0..300i64 {
            // SAFETY: `m` is the live map made above.
            let present = unsafe { gos_rt_map_contains_key_i64(m, k * 7) };
            assert_eq!(present, k % 3 != 0, "key {k}");
        }
        // SAFETY: `m` is the live map made above; the clone is its own.
        let copy = unsafe { gos_rt_map_clone(m) };
        // SAFETY: `m` is the live map this test owns, freed once.
        unsafe { gos_rt_map_free(m) };
        // SAFETY: `copy` is the live clone.
        assert_eq!(unsafe { gos_rt_map_get_i64(copy, 7 * 5) }, 5);
        // SAFETY: `copy` is the live clone this test owns, freed once.
        unsafe { gos_rt_map_free(copy) };
    }

    #[test]
    fn string_keys_and_values_are_owned_by_the_map() {
        let m = gos_rt_map_new(8, 8);
        for (k, v) in [("one", "uno"), ("two", "dos"), ("three", "tres")] {
            // SAFETY: `m` is the live map made above, and the key and value are fresh strings
            // whose shares it takes.
            unsafe {
                gos_rt_map_insert_str_str(
                    m,
                    test_gos_str(k),
                    crate::c_abi::string::alloc_cstring(v.as_bytes()),
                );
            }
        }
        // Replacing a value gives back the one it held.
        // SAFETY: as above.
        unsafe {
            gos_rt_map_insert_str_str(
                m,
                test_gos_str("two"),
                crate::c_abi::string::alloc_cstring(b"zwei"),
            );
        }
        // SAFETY: `m` is live and the probe is a fresh string.
        unsafe { gos_rt_map_remove_str(m, test_gos_str("one")) };
        // SAFETY: `m` is live and the probe is a fresh string.
        let found = unsafe { gos_rt_map_get_str_str(m, test_gos_str("two")) };
        // SAFETY: the lookup answers a live string body.
        let text = unsafe { crate::c_abi::gos_str_arg_string(found) };
        assert_eq!(text, "zwei");
        // SAFETY: `m` is live.
        assert_eq!(unsafe { gos_rt_map_len(m) }, 2);
        // SAFETY: `m` is the live map this test owns, freed once.
        unsafe { gos_rt_map_free(m) };
    }
}

/// Undo records for a `MutexCell::update` on a map.
///
/// The closure changes the cell's map directly. Before a key is first
/// changed, its old value is saved. If the closure returns, the saved values
/// are dropped; if it panics, they are put back, so the cell keeps its old
/// value. This costs time per changed key, not per map entry. An ordered map
/// (`BTreeMap`) saves a reference to its whole table instead.
pub(crate) mod journal {
    use super::super::map_table::{Table, TableKey};
    use super::{ByteKey, ByteKeyRef, EnumEntry, GosMap, MapStorage, MapTable};
    use std::cell::Cell;
    use std::hash::Hash;

    thread_local! {
        /// Set while records are put back, so the writes that do it are not
        /// recorded themselves.
        static REPLAYING: Cell<bool> = const { Cell::new(false) };
    }

    /// A map value the journal can keep a reference to and release.
    pub(crate) trait JournalValue: Sized + 'static {
        /// A new reference to this value, as a read takes.
        ///
        /// # Safety
        ///
        /// The value is live and of the owner class `owner`.
        unsafe fn snapshot(&self, owner: u8) -> Self;
        /// Releases this value's reference.
        ///
        /// # Safety
        ///
        /// The value has a reference to the owner class `owner`.
        unsafe fn release(self, owner: u8);
        /// Marks what this value holds shared across goroutines.
        ///
        /// # Safety
        ///
        /// The value is live and of the owner class `owner`.
        unsafe fn mark_shared(&self, owner: u8);
        /// Whether a value of the owner class `owner` can hold anything to
        /// mark shared.
        fn may_hold(owner: u8) -> bool;
    }

    impl JournalValue for i64 {
        unsafe fn snapshot(&self, owner: u8) -> Self {
            // SAFETY: as this method's contract states.
            unsafe { super::share_owned_value_tag(owner, *self) }
        }
        unsafe fn release(self, owner: u8) {
            // SAFETY: as this method's contract states.
            unsafe { super::release_owned_value_tag(owner, self) }
        }
        unsafe fn mark_shared(&self, owner: u8) {
            // SAFETY: as this method's contract states.
            unsafe { super::mark_value_shared(owner, *self) }
        }
        fn may_hold(owner: u8) -> bool {
            super::owner_child_kind(owner).is_some()
        }
    }

    impl JournalValue for Box<[u8]> {
        unsafe fn snapshot(&self, _owner: u8) -> Self {
            self.clone()
        }
        unsafe fn release(self, _owner: u8) {}
        unsafe fn mark_shared(&self, _owner: u8) {}
        fn may_hold(_owner: u8) -> bool {
            false
        }
    }

    impl JournalValue for EnumEntry {
        unsafe fn snapshot(&self, owner: u8) -> Self {
            if !self.key_node.is_null() {
                // SAFETY: the entry has a reference to its live key node.
                unsafe { crate::c_abi::rc::gos_rt_rc_retain(self.key_node) };
            }
            EnumEntry {
                // SAFETY: as this method's contract states.
                value: unsafe { super::share_owned_value_tag(owner, self.value) },
                key_node: self.key_node,
            }
        }
        unsafe fn release(self, owner: u8) {
            // SAFETY: as this method's contract states.
            unsafe { super::release_owned_value_tag(owner, self.value) };
            if !self.key_node.is_null() {
                // SAFETY: the entry had a reference to its key node.
                unsafe { crate::c_abi::rc::gos_rt_rc_release(self.key_node) };
            }
        }
        unsafe fn mark_shared(&self, owner: u8) {
            // SAFETY: as this method's contract states.
            unsafe { super::mark_value_shared(owner, self.value) };
            if !self.key_node.is_null() {
                // SAFETY: the entry has a reference to its live key node.
                unsafe {
                    crate::c_abi::rc::mark_shared_child(
                        gossamer_abi::rc::RC_CHILD_RC,
                        self.key_node,
                    );
                }
            }
        }
        fn may_hold(_owner: u8) -> bool {
            true
        }
    }

    /// A table key the journal can save and put back. A saved key is cheap to
    /// make: the undo path alone builds an owned key from it again.
    pub(crate) trait JournalKey: Hash + Eq + Clone + TableKey + 'static {
        /// The key as a record keeps it.
        type Saved: Hash + Eq + Clone + 'static;
        fn save(&self) -> Self::Saved;
        fn restore(saved: &Self::Saved) -> Self;
        /// The value `saved` holds in `table`.
        fn find<'t, V>(table: &'t Table<Self, V>, saved: &Self::Saved) -> Option<&'t V>;
    }

    impl JournalKey for i64 {
        type Saved = i64;
        fn save(&self) -> i64 {
            *self
        }
        fn restore(saved: &i64) -> i64 {
            *saved
        }
        fn find<'t, V>(table: &'t Table<i64, V>, saved: &i64) -> Option<&'t V> {
            table.get(saved)
        }
    }

    impl JournalKey for ByteKey {
        type Saved = SavedBytes;
        fn save(&self) -> SavedBytes {
            SavedBytes::new(self.as_slice())
        }
        fn restore(saved: &SavedBytes) -> ByteKey {
            ByteKey::from(saved.as_slice())
        }
        fn find<'t, V>(table: &'t Table<ByteKey, V>, saved: &SavedBytes) -> Option<&'t V> {
            table.get(ByteKeyRef::new(saved.as_slice()))
        }
    }

    /// The longest key a record keeps without an allocation of its own.
    const INLINE_KEY: usize = 30;

    /// A byte key a record keeps: in place when short, as most map keys are.
    #[derive(Clone)]
    pub(crate) enum SavedBytes {
        Inline { len: u8, bytes: [u8; INLINE_KEY] },
        Heap(Box<[u8]>),
    }

    impl SavedBytes {
        fn new(key: &[u8]) -> Self {
            match u8::try_from(key.len()) {
                Ok(len) if key.len() <= INLINE_KEY => {
                    let mut bytes = [0; INLINE_KEY];
                    bytes[..key.len()].copy_from_slice(key);
                    SavedBytes::Inline { len, bytes }
                }
                _ => SavedBytes::Heap(key.into()),
            }
        }

        fn as_slice(&self) -> &[u8] {
            match self {
                SavedBytes::Inline { len, bytes } => &bytes[..usize::from(*len)],
                SavedBytes::Heap(bytes) => bytes,
            }
        }
    }

    impl PartialEq for SavedBytes {
        fn eq(&self, other: &Self) -> bool {
            self.as_slice() == other.as_slice()
        }
    }

    impl Eq for SavedBytes {}

    impl Hash for SavedBytes {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            self.as_slice().hash(state);
        }
    }

    /// The records of one update, all of one table's key and value types.
    trait RecordLog: std::any::Any {
        fn is_empty(&self) -> bool;
        /// Releases the old values, first marking shared across goroutines
        /// the value each recorded key now holds in the table at `table`,
        /// and empties the log.
        ///
        /// # Safety
        ///
        /// `table` is the live table of the log's types the cell's map holds,
        /// and nothing else writes it; no record was undone.
        unsafe fn commit(&mut self, table: Option<usize>);
        /// Puts every recorded key back as it was in the table at `table`,
        /// latest first, and empties the log.
        ///
        /// # Safety
        ///
        /// As for [`RecordLog::commit`].
        unsafe fn undo(&mut self, table: usize);
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
    }

    /// The writes an update records before its records are indexed by key;
    /// most updates write a key or two, which a scan finds faster.
    const SCANNED_RECORDS: usize = 8;

    /// The records a log keeps room for between updates. A larger update's
    /// room is given back, so one large update does not hold its memory.
    const SPARE_RECORDS_KEPT: usize = 64;

    struct TypedLog<K: JournalKey, V> {
        owner: u8,
        /// Each key's state before the update first wrote it, in write order.
        records: Vec<(K::Saved, Option<V>)>,
        /// The keys recorded, once there are more than a scan suits.
        touched: hashbrown::HashSet<K::Saved, rustc_hash::FxBuildHasher>,
    }

    impl<K: JournalKey, V: JournalValue> TypedLog<K, V> {
        /// Whether `key` is written for the first time in this update,
        /// noting it as written.
        fn first_write(&mut self, key: &K::Saved) -> bool {
            if !self.touched.is_empty() {
                return self.touched.insert(key.clone());
            }
            if self.records.iter().any(|(k, _)| k == key) {
                return false;
            }
            if self.records.len() >= SCANNED_RECORDS {
                self.touched
                    .extend(self.records.iter().map(|(k, _)| k.clone()));
                self.touched.insert(key.clone());
            }
            true
        }

        fn reset(&mut self) {
            self.records.clear();
            if self.records.capacity() > SPARE_RECORDS_KEPT {
                self.records.shrink_to(SPARE_RECORDS_KEPT);
            }
            if !self.touched.is_empty() {
                self.touched.clear();
                if self.touched.capacity() > SPARE_RECORDS_KEPT {
                    self.touched.shrink_to(SPARE_RECORDS_KEPT);
                }
            }
        }
    }

    impl<K: JournalKey, V: JournalValue> RecordLog for TypedLog<K, V> {
        fn is_empty(&self) -> bool {
            self.records.is_empty()
        }

        unsafe fn commit(&mut self, table: Option<usize>) {
            let owner = self.owner;
            let table = table
                .filter(|_| V::may_hold(owner))
                // SAFETY: as this method's contract states.
                .map(|table| unsafe { &*(table as *const Table<K, V>) });
            for (key, old) in self.records.drain(..) {
                if let Some(table) = table
                    && let Some(value) = K::find(table, &key)
                {
                    // SAFETY: the table holds the value, of its owner class.
                    unsafe { value.mark_shared(owner) };
                }
                if let Some(old) = old {
                    // SAFETY: the record had a reference to the old value.
                    unsafe { old.release(owner) };
                }
            }
            self.reset();
        }

        unsafe fn undo(&mut self, table: usize) {
            let owner = self.owner;
            // SAFETY: as this method's contract states.
            let table = unsafe { &mut *(table as *mut Table<K, V>) };
            for (key, old) in self.records.drain(..).rev() {
                let key = K::restore(&key);
                if let Some(current) = table.remove(&key) {
                    // SAFETY: the table had a reference to the value it held.
                    unsafe { current.release(owner) };
                }
                if let Some(old) = old {
                    table.insert(key, old);
                }
            }
            self.reset();
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    /// The journals of one goroutine's `MutexCell` updates.
    #[derive(Default)]
    pub(crate) struct Journals {
        /// The updates running, innermost last.
        open: Vec<Journal>,
        /// The emptied log of the last update, kept for the next so an update
        /// allocates none.
        spare: Option<Box<dyn RecordLog>>,
    }

    impl Journals {
        pub(crate) fn is_empty(&self) -> bool {
            self.open.is_empty()
        }
    }

    /// The journal of one `MutexCell` update.
    pub(crate) struct Journal {
        /// The cell's own map.
        cell_map: usize,
        /// The address of that map's table slot.
        cell_table: usize,
        /// The address of its hashed table, whose writes are recorded; 0 when
        /// it had none.
        inner: usize,
        /// The owner class of its values.
        owner: u8,
        /// The whole table, kept for a map whose writes are not recorded.
        whole: Option<MapTable>,
        /// The writes recorded, once the update has written.
        log: Option<Box<dyn RecordLog>>,
    }

    impl Journal {
        fn wrote(&self) -> bool {
            self.log.as_ref().is_some_and(|log| !log.is_empty())
        }
    }

    /// Whether the running goroutine has a journal open.
    #[inline]
    pub(crate) fn active() -> bool {
        crate::c_abi::panic::has_map_journals()
    }

    /// The address of the hashed table `storage` keeps its entries in, when
    /// the journal records its writes.
    pub(super) fn table_address(storage: &MapStorage) -> Option<usize> {
        match storage {
            MapStorage::I64I64(t) if !t.is_ordered() => Some(std::ptr::from_ref(t) as usize),
            MapStorage::StrI64(t) if !t.is_ordered() => Some(std::ptr::from_ref(t) as usize),
            MapStorage::StrStr(t) if !t.is_ordered() => Some(std::ptr::from_ref(t) as usize),
            MapStorage::I64Str(t) if !t.is_ordered() => Some(std::ptr::from_ref(t) as usize),
            MapStorage::Bytes(t) if !t.is_ordered() => Some(std::ptr::from_ref(t) as usize),
            MapStorage::SkeyVal { entries, .. } if !entries.is_ordered() => {
                Some(std::ptr::from_ref(entries) as usize)
            }
            MapStorage::EkeyVal { entries } if !entries.is_ordered() => {
                Some(std::ptr::from_ref(entries) as usize)
            }
            _ => None,
        }
    }

    /// Opens a journal for an update of the cell whose map is `cell_map`.
    ///
    /// # Safety
    ///
    /// `cell_map` is the live map the cell guards, and the cell's lock is held.
    pub(crate) unsafe fn begin(cell_map: *const GosMap) {
        // SAFETY: as this function's contract states.
        let map = unsafe { &*cell_map };
        let owner = super::map_value_owner(map);
        // Every write of this goroutine's to the map lands in the journal from
        // here on, so it takes the map's own lock no more.
        map.storage.journaled_by.store(
            crate::c_abi::panic::goroutine_word(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let mut guard = map.storage.lock();
        // The table becomes the map's own, so a write lands where the journal
        // looks; a table only the cell holds moves without a copy.
        let own: &mut MapStorage = &mut guard;
        let (inner, whole) = match table_address(own) {
            Some(address) => (address, None),
            None if matches!(&*guard, MapStorage::Empty) => (0, None),
            None => (0, Some(guard.table().share(owner))),
        };
        drop(guard);
        crate::c_abi::panic::with_map_journals(|journals| {
            journals.open.push(Journal {
                cell_map: cell_map as usize,
                cell_table: map.storage.inner.data_ptr() as usize,
                inner,
                owner,
                whole,
                log: None,
            });
        });
    }

    /// Set in a map's owner word beside the goroutine's word for an update
    /// that holds the map without a journal. The word is an address, so its
    /// low bit is free.
    pub(crate) const HELD_WITHOUT_JOURNAL: usize = 1;

    /// Marks the map `cell_map` as held by the running goroutine for an
    /// update that keeps no journal: one whose only write is the last thing it
    /// does that can panic, so a panic leaves nothing to undo. [`finish`]
    /// gives the map back.
    ///
    /// # Safety
    ///
    /// As for [`begin`], and the map's values hold no counted value, so a
    /// write leaves nothing to mark shared.
    pub(crate) unsafe fn hold(cell_map: *const GosMap) {
        // SAFETY: as this function's contract states.
        let map = unsafe { &*cell_map };
        map.storage.journaled_by.store(
            crate::c_abi::panic::goroutine_word() | HELD_WITHOUT_JOURNAL,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Whether the table slot at `slot` is that of a map an update journals.open.
    pub(crate) fn is_cell_table(slot: usize) -> bool {
        crate::c_abi::panic::with_map_journals(|journals| {
            journals.open.iter().any(|j| j.cell_table == slot)
        })
    }

    /// The table at `before`, which an update journals, now lives at `after`.
    pub(crate) fn moved(before: usize, after: Option<usize>) {
        crate::c_abi::panic::with_map_journals(|journals| {
            for journal in journals.open.iter_mut().filter(|j| j.inner == before) {
                journal.inner = after.unwrap_or(0);
            }
        });
    }

    /// Closes the journal of the update of `cell_map`: keeps what the update
    /// wrote when `commit`, and puts the map back as it was otherwise.
    ///
    /// A commit also marks shared across goroutines each value the update
    /// wrote, when it recorded every write key by key, and answers whether it
    /// did: the rest of the map was marked when the cell was made.
    ///
    /// # Safety
    ///
    /// `cell_map` is live and the cell's lock is still held, so nothing else
    /// writes its map.
    pub(crate) unsafe fn finish(cell_map: *const GosMap, commit: bool) -> bool {
        // A map held without a journal holds no counted value, so what the
        // update wrote needs no marking.
        // SAFETY: as this function's contract states.
        let owner = unsafe { &*cell_map }
            .storage
            .journaled_by
            .load(std::sync::atomic::Ordering::Relaxed);
        if owner & HELD_WITHOUT_JOURNAL != 0 {
            // SAFETY: as this function's contract states.
            unsafe { &*cell_map }
                .storage
                .journaled_by
                .store(0, std::sync::atomic::Ordering::Relaxed);
            return true;
        }
        // The table the writes landed in, read where the map keeps it now and
        // while the journal still marks the map as this goroutine's: a write
        // may have given the map a table of its own since `begin`.
        let current = if commit {
            // SAFETY: as this function's contract states.
            let map = unsafe { &*cell_map };
            table_address(&map.storage.read())
        } else {
            None
        };
        let journal = crate::c_abi::panic::with_map_journals(|journals| {
            let at = journals
                .open
                .iter()
                .rposition(|j| j.cell_map == cell_map as usize)?;
            Some(journals.open.remove(at))
        });
        // SAFETY: as this function's contract states.
        unsafe { &*cell_map }
            .storage
            .journaled_by
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let Some(mut journal) = journal else {
            return false;
        };
        if commit {
            let table = if journal.whole.is_none() && journal.inner != 0 {
                current
            } else {
                None
            };
            let recorded = table.is_some();
            if let Some(mut log) = journal.log.take() {
                // SAFETY: `table` is the map's live table, of the log's types,
                // the cell's lock keeps every other writer out, and no record
                // of this journal was undone.
                unsafe { log.commit(table) };
                spare(log);
            }
            if let Some(mut whole) = journal.whole.take() {
                // SAFETY: the journal had a reference to the whole table.
                unsafe { whole.release_entries(journal.owner) };
            }
            return recorded;
        }
        // A hashed table nothing wrote has nothing to put back.
        if journal.whole.is_none() && journal.inner != 0 && !journal.wrote() {
            return false;
        }
        // SAFETY: as this function's contract states.
        let map = unsafe { &mut *cell_map.cast_mut() };
        let mut guard = map.storage.lock();
        guard.unpin();
        if let Some(whole) = journal.whole.take() {
            let mut current = std::mem::replace(guard.table(), whole);
            drop(guard);
            // SAFETY: the map had a reference to the table it wrote.
            unsafe { current.release_entries(journal.owner) };
        } else if journal.inner == 0 && !journal.wrote() {
            // The map was empty when the update began.
            let mut current = std::mem::replace(guard.table(), MapTable::own(MapStorage::Empty));
            drop(guard);
            // SAFETY: the map had a reference to the table it wrote.
            unsafe { current.release_entries(journal.owner) };
        } else {
            REPLAYING.with(|r| r.set(true));
            // A table the closure's copies still share becomes the map's own
            // first, so the records go back into the map alone.
            let own: &mut MapStorage = &mut guard;
            let address = table_address(own);
            if let Some(address) = address
                && let Some(mut log) = journal.log.take()
            {
                // SAFETY: the map's table is of the log's types, and the
                // cell's lock keeps every other writer out.
                unsafe { log.undo(address) };
                spare(log);
            }
            REPLAYING.with(|r| r.set(false));
            drop(guard);
        }
        let len = map.storage.lock().len();
        map.len_cache.set(i64::try_from(len).unwrap_or(i64::MAX));
        false
    }

    /// Keeps the emptied `log` for this goroutine's next update.
    fn spare(log: Box<dyn RecordLog>) {
        crate::c_abi::panic::with_map_journals(|journals| journals.spare = Some(log));
    }

    /// Records the state of `key` in `table` before a write to it, when the
    /// table is one an update journals and the key was not recorded yet.
    /// `old` is the value the key holds now.
    pub(crate) fn record<K, V>(table: &Table<K, V>, key: &K, old: Option<&V>)
    where
        K: JournalKey,
        V: JournalValue,
    {
        record_at(std::ptr::from_ref(table) as usize, key, old);
    }

    /// [`record`] for the table at `address`.
    pub(crate) fn record_at<K, V>(address: usize, key: &K, old: Option<&V>)
    where
        K: JournalKey,
        V: JournalValue,
    {
        if REPLAYING.with(Cell::get) {
            return;
        }
        crate::c_abi::panic::with_map_journals(|journals| {
            let Journals { open, spare } = journals;
            let Some(journal) = open
                .iter_mut()
                .rev()
                .find(|j| j.inner != 0 && j.inner == address)
            else {
                return;
            };
            let owner = journal.owner;
            let log = journal.log.get_or_insert_with(|| {
                spare
                    .take()
                    .filter(|log| (**log).type_id() == std::any::TypeId::of::<TypedLog<K, V>>())
                    .unwrap_or_else(|| {
                        Box::new(TypedLog::<K, V> {
                            owner,
                            records: Vec::new(),
                            touched: hashbrown::HashSet::default(),
                        })
                    })
            });
            let Some(log) = log.as_any_mut().downcast_mut::<TypedLog<K, V>>() else {
                return;
            };
            log.owner = owner;
            let saved = key.save();
            if !log.first_write(&saved) {
                return;
            }
            // SAFETY: the value is live in the table, of the table's owner
            // class.
            let old = old.map(|v| unsafe { v.snapshot(owner) });
            log.records.push((saved, old));
        });
    }

    /// Whether the maps `a` and `b` hold one hashed table: a copy of a map
    /// shares its table until one of the two writes.
    ///
    /// # Safety
    ///
    /// `a` and `b` are live maps.
    pub(crate) unsafe fn same_table(a: *const GosMap, b: *const GosMap) -> bool {
        // SAFETY: as this function's contract states.
        let (a, b) = unsafe { (&*a, &*b) };
        let first = table_address(&a.storage.read());
        first.is_some() && first == table_address(&b.storage.read())
    }

    /// Whether `storage` is the table of a map an update journals.open.
    pub(super) fn covers(storage: &MapStorage) -> bool {
        let Some(address) = table_address(storage) else {
            return false;
        };
        crate::c_abi::panic::with_map_journals(|journals| {
            journals.open.iter().any(|j| j.inner == address)
        })
    }

    /// Records every key of `storage` before a write that replaces them all.
    pub(super) fn record_all(storage: &MapStorage) {
        if !active() {
            return;
        }
        fn each<K, V>(table: &Table<K, V>)
        where
            K: JournalKey,
            V: JournalValue,
        {
            for (k, v) in table {
                record(table, k, Some(v));
            }
        }
        match storage {
            MapStorage::I64I64(t) => each(t),
            MapStorage::StrI64(t) => each(t),
            MapStorage::StrStr(t) | MapStorage::Bytes(t) => each(t),
            MapStorage::I64Str(t) => each(t),
            MapStorage::SkeyVal { entries, .. } => each(entries),
            MapStorage::EkeyVal { entries } => each(entries),
            MapStorage::Empty => {}
        }
    }
}
