//! Pinning: keeping a value until the program exits, without counting
//! references to it.
//! Requests on every core read the same handler data: routes, settings, and
//! data loaded at startup. Without pinning, each copy of a string or vector
//! would update a reference count shared by all cores, which is slow. Retain
//! and release skip pinned values.
//! Pinned values are never freed. So anything that needs cleanup (a type with
//! `impl Drop`, a guard, a lock, a file, a channel) is not pinned, and neither
//! is anything that contains one.
//! The amount a process can pin is limited (`Allowance`). A development
//! server may replace its handler many times, and each one must be freed, so
//! nothing more is pinned once a server has stopped.

use gossamer_abi::rc::{
    RC_CHILD_DEQUE, RC_CHILD_HEAP, RC_CHILD_ITER, RC_CHILD_ITER_PAIR, RC_CHILD_MAP, RC_CHILD_RC,
    RC_CHILD_SET, RC_CHILD_VEC, RC_KIND_FINALIZED, RC_KIND_STRUCT_GUARDED, rc_kind,
};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};

use rustc_hash::FxHashMap;

use super::copy_blob::visit_guarded_children;
use super::{
    header_ptr, in_region_arena, is_armed, meta_of, pin_count, untag_rc, visit_entries,
    visit_layout_entry_slots,
};

/// The most handlers a process can pin. Long-running programs have only a few
/// servers.
#[cfg(not(target_arch = "wasm32"))]
const MAX_HANDLERS: usize = 4;

/// The most memory a process can pin. Larger handlers use normal reference
/// counting.
const MAX_BYTES: usize = 64 << 20;

/// Estimated size of a counted node.
const NODE_BYTES: usize = 64;

/// How much a process has pinned.
struct Allowance {
    #[cfg(not(target_arch = "wasm32"))]
    handlers: AtomicUsize,
    bytes: AtomicUsize,
    #[cfg(not(target_arch = "wasm32"))]
    /// Set once any server has stopped. Nothing is pinned after that.
    server_stopped: AtomicBool,
}

impl Allowance {
    const fn new() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            handlers: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            #[cfg(not(target_arch = "wasm32"))]
            server_stopped: AtomicBool::new(false),
        }
    }

    /// Adds one pinned handler, or returns `false` if no more are allowed.
    #[cfg(not(target_arch = "wasm32"))]
    fn take_handler(&self) -> bool {
        !self.server_stopped.load(Ordering::Acquire)
            && self
                .handlers
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                    (taken < MAX_HANDLERS).then_some(taken + 1)
                })
                .is_ok()
    }

    /// Adds `bytes` of pinned memory, or returns `false` if it is over the limit.
    fn take_bytes(&self, bytes: usize) -> bool {
        self.bytes
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                taken.checked_add(bytes).filter(|total| *total <= MAX_BYTES)
            })
            .is_ok()
    }
}

static ALLOWANCE: Allowance = Allowance::new();

/// Whether a handler may be pinned, counting it if so. `reloadable` is the
/// server's `reloadable` setting.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn may_pin_handler(reloadable: bool) -> bool {
    !reloadable && ALLOWANCE.take_handler()
}

/// Stops all further pinning when dropped, which marks that a server has
/// stopped.
#[must_use]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct Serving(());

#[cfg(not(target_arch = "wasm32"))]
impl Serving {
    pub(crate) fn new() -> Self {
        Self(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Serving {
    fn drop(&mut self) {
        ALLOWANCE.server_stopped.store(true, Ordering::Release);
    }
}

/// A value found by the walk.
struct Found {
    /// Its child kind ([`gossamer_abi::rc`]).
    kind: i64,
    value: *mut u8,
    /// Indexes in [`Walk::found`] of the values that contain it.
    holders: Vec<usize>,
    /// Whether it, or anything inside it, needs cleanup beyond freeing memory.
    cleans_up: bool,
}

/// All values reachable from a root, without duplicates.
#[derive(Default)]
struct Walk {
    found: Vec<Found>,
    places: FxHashMap<usize, usize>,
    strings: Vec<*const std::os::raw::c_char>,
    /// Estimated memory used by the values found.
    bytes: usize,
}

impl Walk {
    /// Records that `value` is inside `holder`, or inside the root if there is no
    /// holder.
    ///
    /// # Safety
    ///
    /// `value` is a live value of child kind `kind`, or null.
    unsafe fn note(&mut self, kind: i64, value: *mut u8, holder: Option<usize>) {
        let value = match kind {
            RC_CHILD_RC => untag_rc(value),
            // Releasing a lazy iterator drops its state, so it needs cleanup.
            RC_CHILD_ITER | RC_CHILD_ITER_PAIR => {
                if let Some(holder) = holder {
                    self.found[holder].cleans_up = true;
                }
                return;
            }
            RC_CHILD_VEC | RC_CHILD_HEAP | RC_CHILD_MAP | RC_CHILD_SET | RC_CHILD_DEQUE => value,
            // Weak references do not keep a value alive. JSON handles and error fields are
            // never shared.
            _ => return,
        };
        if value.is_null() || in_region_arena(value) {
            return;
        }
        // SAFETY: `value` is a live counted value (the caller's contract).
        if kind == RC_CHILD_RC && unsafe { crate::c_abi::string::is_gos_string(value.cast()) } {
            // Strings have no children, and pinning one twice is harmless.
            // SAFETY: the probe above found a live string.
            self.bytes += unsafe { crate::c_abi::string::held_bytes(value.cast()) };
            self.strings.push(value.cast());
            return;
        }
        let next = self.found.len();
        let place = *self.places.entry(value.addr()).or_insert(next);
        if place == next {
            self.found.push(Found {
                kind,
                value,
                holders: Vec::new(),
                cleans_up: false,
            });
        }
        self.found[place].holders.extend(holder);
    }

    /// Finds everything inside the values recorded so far. Returns `false` if it
    /// is over the pinning limit.
    ///
    /// # Safety
    ///
    /// Every recorded value is live and not written during the call.
    unsafe fn follow(&mut self) -> bool {
        let mut at = 0;
        while at < self.found.len() {
            if self.bytes > MAX_BYTES {
                return false;
            }
            let (kind, value) = (self.found[at].kind, self.found[at].value);
            // SAFETY: `value` is a live value of child kind `kind` (contract of
            // `note`), so what it holds is live.
            unsafe {
                match kind {
                    RC_CHILD_RC => {
                        let meta = meta_of(header_ptr(value));
                        self.bytes += NODE_BYTES;
                        let finalized = !meta.is_null() && rc_kind(*meta) == RC_KIND_FINALIZED;
                        // A cell whose value can hold nothing with a cleanup
                        // only frees memory when released, so it does not keep
                        // its holders from being pinned; its value changes, so
                        // the walk does not enter it.
                        let quiet_cell =
                            finalized && crate::c_abi::mutex_cell::guards_no_cleanup(value);
                        if (finalized && !quiet_cell) || is_armed(header_ptr(value)) {
                            self.found[at].cleans_up = true;
                        }
                        if !finalized {
                            visit_entries(value, |kind, child| {
                                self.note(kind, child, Some(at));
                            });
                        }
                    }
                    RC_CHILD_VEC | RC_CHILD_HEAP => {
                        self.bytes += crate::c_abi::vec::held_bytes(&*value.cast());
                        crate::c_abi::vec::visit_held(&*value.cast(), |kind, child| {
                            self.note(kind, child, Some(at));
                        });
                    }
                    RC_CHILD_MAP => {
                        let map = &*value.cast();
                        self.bytes += crate::c_abi::map::held_bytes(map);
                        if crate::c_abi::map::keys_clean_up(map) {
                            self.found[at].cleans_up = true;
                        }
                        crate::c_abi::map::visit_held(map, |kind, child| {
                            self.note(kind, child, Some(at));
                        });
                    }
                    RC_CHILD_SET => crate::c_abi::set::visit_held(&*value.cast(), |kind, child| {
                        self.note(kind, child, Some(at));
                    }),
                    RC_CHILD_DEQUE => {
                        // Deques are written in place, like heaps.
                        let store = crate::c_abi::deque::store_of(value.cast());
                        self.note(RC_CHILD_HEAP, store.cast(), Some(at));
                    }
                    _ => {}
                }
            }
            at += 1;
        }
        self.bytes <= MAX_BYTES
    }

    /// Pins everything reachable from the recorded values, or nothing if it is
    /// over the limit. Pinning only part is not possible, because a pinned value
    /// never releases what it contains.
    ///
    /// # Safety
    ///
    /// As [`Walk::follow`].
    unsafe fn pin_within_allowance(mut self) {
        // SAFETY: this function's contract is the one the callees state.
        unsafe {
            if self.follow() && ALLOWANCE.take_bytes(self.bytes) {
                self.pin();
            }
        }
    }

    /// Marks everything that contains a value needing cleanup.
    fn spread_cleanup(&mut self) {
        let mut work: Vec<usize> = (0..self.found.len())
            .filter(|&at| self.found[at].cleans_up)
            .collect();
        while let Some(at) = work.pop() {
            for holder in std::mem::take(&mut self.found[at].holders) {
                if !self.found[holder].cleans_up {
                    self.found[holder].cleans_up = true;
                    work.push(holder);
                }
            }
        }
    }

    /// Pins every value that needs no cleanup.
    ///
    /// # Safety
    ///
    /// As [`Walk::follow`], after it.
    unsafe fn pin(mut self) {
        self.spread_cleanup();
        for text in self.strings {
            // SAFETY: the walk found each string live, and nothing has released one since.
            unsafe { crate::c_abi::string::str_pin(text) };
        }
        for Found {
            kind,
            value,
            cleans_up,
            ..
        } in self.found
        {
            if cleans_up {
                continue;
            }
            // SAFETY: `value` is a live value of child kind `kind`.
            unsafe {
                match kind {
                    RC_CHILD_RC => pin_count(header_ptr(value)),
                    RC_CHILD_VEC => crate::c_abi::vec::vec_pin(value.cast()),
                    RC_CHILD_MAP => crate::c_abi::map::map_pin(&*value.cast()),
                    // Heaps and deques are written in place, and reading a set does not update a
                    // count.
                    _ => {}
                }
            }
        }
    }
}

/// Pins the counted node `payload` and everything it holds that has no cleanup
/// (see the module comment). Null-safe.
/// Called once for a handler when its server starts, after marking it shared.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rc_pin(payload: *mut u8) {
    let mut walk = Walk::default();
    // SAFETY: `payload` is this shim's argument, a live counted value or null (C-ABI contract).
    unsafe {
        walk.note(RC_CHILD_RC, payload, None);
        walk.pin_within_allowance();
    }
}

/// [`gos_rt_rc_pin`] for each counted field of a struct held by value. `base`
/// points to the struct and `meta` describes its fields.
///
/// # Safety
/// `base` must name the words `meta` describes, or be null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_aggr_pin_children(base: *mut u8, meta: *const i64) {
    if base.is_null() || meta.is_null() {
        return;
    }
    let mut walk = Walk::default();
    // SAFETY: `base` and `meta` are this shim's arguments, non-null (checked above), with `base`
    // laid out as `meta` describes (C-ABI contract), so each field's value is live.
    unsafe {
        if rc_kind(*meta) == RC_KIND_STRUCT_GUARDED {
            visit_guarded_children(base, meta, |child| walk.note(RC_CHILD_RC, child, None));
        } else {
            visit_layout_entry_slots(base, meta, 0, |kind, _slot, child| {
                walk.note(kind, child, None);
            });
        }
        walk.pin_within_allowance();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c_abi::rc::{gos_rt_rc_alloc, gos_rt_rc_release, gos_rt_rc_retain, rc_count_word};
    use crate::c_abi::string::{gos_rt_str_retain, str_count_word, test_gos_str};
    use crate::c_abi::vec::{gos_rt_vec_new_typed, gos_rt_vec_push_i64, vec_elem_kind, vec_rc};

    static VEC_AND_NODE: [i64; 6] = [
        gossamer_abi::rc::RC_KIND_STRUCT,
        1,
        0,
        2,
        gossamer_abi::rc::RC_CHILD_VEC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT,
        1,
    ];

    /// A node holding `vec` and `node`, over the caller's shares of both.
    unsafe fn holder(vec: *mut u8, node: *mut u8) -> *mut u8 {
        // SAFETY: the layout describes the two words written below.
        unsafe {
            let holder = gos_rt_rc_alloc(16, VEC_AND_NODE.as_ptr());
            // Payload words hold children as exposed addresses, as compiled
            // code stores them.
            holder.cast::<usize>().write(vec.expose_provenance());
            holder
                .add(8)
                .cast::<usize>()
                .write(node.expose_provenance());
            holder
        }
    }

    #[test]
    fn a_process_whose_servers_come_and_go_pins_no_more_handlers() {
        let allowance = Allowance::new();
        assert!(allowance.take_handler());
        allowance.server_stopped.store(true, Ordering::Release);
        assert!(!allowance.take_handler());
        assert!(!may_pin_handler(true), "a reloadable server never pins");
    }

    #[test]
    fn a_process_pins_a_bounded_number_of_handlers_and_bytes() {
        let allowance = Allowance::new();
        let taken = (0..MAX_HANDLERS * 2)
            .filter(|_| allowance.take_handler())
            .count();
        assert_eq!(taken, MAX_HANDLERS);
        assert!(allowance.take_bytes(MAX_BYTES - 10));
        assert!(!allowance.take_bytes(11));
        assert!(allowance.take_bytes(10));
        assert!(!allowance.take_bytes(usize::MAX));
    }

    #[test]
    fn a_graph_past_the_bound_is_left_counted() {
        // SAFETY: every value is built here and used while live.
        unsafe {
            let text = test_gos_str("held by a handler too large to pin");
            let names = gos_rt_vec_new_typed(8, vec_elem_kind::STRING);
            crate::c_abi::gos_rt_vec_reserve_at_least(names, (MAX_BYTES / 8) as i64 + 1);
            gos_rt_vec_push_i64(names, text as i64);
            let root = holder(names.cast(), std::ptr::null_mut());
            let before = (rc_count_word(root), vec_rc(&*names), str_count_word(text));
            gos_rt_rc_pin(root);
            assert_eq!(
                before,
                (rc_count_word(root), vec_rc(&*names), str_count_word(text))
            );
            gos_rt_rc_release(root);
        }
    }

    #[test]
    fn a_pinned_graph_is_counted_by_no_one() {
        // SAFETY: every value is built here and used while live.
        unsafe {
            let text = test_gos_str("a name every request copies");
            let names = gos_rt_vec_new_typed(8, vec_elem_kind::STRING);
            gos_rt_vec_push_i64(names, text as i64);
            let inner = holder(std::ptr::null_mut(), std::ptr::null_mut());
            let root = holder(names.cast(), inner);
            gos_rt_rc_pin(root);
            let before = (
                rc_count_word(root),
                rc_count_word(inner),
                vec_rc(&*names),
                str_count_word(text),
            );
            for _ in 0..3 {
                gos_rt_rc_retain(root);
                gos_rt_rc_retain(inner);
                gos_rt_str_retain(text);
                crate::c_abi::vec::gos_rt_vec_retain(names);
            }
            for _ in 0..5 {
                gos_rt_rc_release(root);
                gos_rt_rc_release(inner);
                crate::c_abi::string::gos_rt_str_free(text.cast_mut());
                crate::c_abi::map::gos_rt_vec_free(names);
            }
            let after = (
                rc_count_word(root),
                rc_count_word(inner),
                vec_rc(&*names),
                str_count_word(text),
            );
            assert_eq!(before, after);
            assert_eq!((*names).len, 1);
        }
    }

    #[test]
    fn a_value_that_holds_cleanup_keeps_its_count() {
        static DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        struct Noted;
        crate::c_abi::rc::managed_handle!(Noted);
        impl Drop for Noted {
            fn drop(&mut self) {
                DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let layout = crate::c_abi::rc::finalized_meta::<Noted>();
        // SAFETY: every value is built here and used while live; `Noted` has no bytes to
        // initialise.
        unsafe {
            let cleanup = gos_rt_rc_alloc(8, layout.as_ptr());
            let plain = holder(std::ptr::null_mut(), std::ptr::null_mut());
            let inner = holder(std::ptr::null_mut(), cleanup);
            let rows = gos_rt_vec_new_typed(8, vec_elem_kind::RC_ENUM);
            gos_rt_vec_push_i64(rows, plain as i64);
            let root = holder(rows.cast(), inner);
            gos_rt_rc_pin(root);
            let pinned = rc_count_word(plain);
            gos_rt_rc_retain(plain);
            assert_eq!(rc_count_word(plain), pinned, "a value beside it is pinned");
            gos_rt_rc_release(root);
            assert_eq!(DROPS.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn a_cell_of_values_that_only_free_memory_leaves_its_holder_pinnable() {
        // A boxed cell over an empty map of counted values, as
        // `MutexCell::new({})` of a `Map<String, Struct>` builds it.
        // SAFETY: every value is built here and used while live.
        let holder_of_cell = |marked: bool| unsafe {
            let map = crate::c_abi::map::gos_rt_map_new(8, 8);
            crate::c_abi::map::gos_rt_map_set_blob_values(map);
            let boxed = gos_rt_vec_new_typed(8, vec_elem_kind::MAP);
            gos_rt_vec_push_i64(boxed, map as i64);
            let cell = crate::c_abi::mutex_cell::gos_rt_mutex_cell_box_new(boxed);
            if marked {
                crate::c_abi::mutex_cell::gos_rt_mutex_cell_frees_only_memory(cell);
            }
            holder(std::ptr::null_mut(), cell.cast())
        };
        let mask = gossamer_abi::rc::header::STRONG_COUNT_MASK;
        let pinned_min = gossamer_abi::rc::header::STRONG_PINNED_MIN;
        // SAFETY: each holder is live until released here, or pinned for good.
        unsafe {
            let unknown = holder_of_cell(false);
            gos_rt_rc_pin(unknown);
            assert!(
                rc_count_word(unknown) & mask < pinned_min,
                "a cell whose values may need cleanup keeps its holder counted"
            );
            gos_rt_rc_release(unknown);
            let plain = holder_of_cell(true);
            gos_rt_rc_pin(plain);
            assert!(
                rc_count_word(plain) & mask >= pinned_min,
                "a cell the compiler found frees only memory leaves its holder pinnable"
            );
        }
    }

    #[test]
    fn a_copy_of_a_pinned_vector_is_written_apart_from_it() {
        // SAFETY: every value is built here and used while live.
        unsafe {
            let rows = gos_rt_vec_new_typed(8, vec_elem_kind::PRIMITIVE);
            for n in 0..40 {
                gos_rt_vec_push_i64(rows, n);
            }
            let root = holder(rows.cast(), std::ptr::null_mut());
            gos_rt_rc_pin(root);
            let copy = crate::c_abi::gos_rt_vec_clone(rows);
            assert_eq!((*copy).ptr.as_const_ptr(), (*rows).ptr.as_const_ptr());
            gos_rt_vec_push_i64(copy, 40);
            assert_eq!(((*rows).len, (*copy).len), (40, 41));
            assert_ne!((*copy).ptr.as_const_ptr(), (*rows).ptr.as_const_ptr());
            crate::c_abi::map::gos_rt_vec_free(copy);
            let again = crate::c_abi::gos_rt_vec_clone(rows);
            crate::c_abi::map::gos_rt_vec_free(again);
            assert_eq!(crate::c_abi::gos_rt_vec_get_i64(rows, 39), 39);
        }
    }

    #[test]
    fn a_pinned_map_reads_the_same_while_another_thread_writes_it() {
        use crate::c_abi::map::{
            gos_rt_map_get_i64, gos_rt_map_insert_i64_i64, gos_rt_map_len, gos_rt_map_new,
        };
        static MAP_ONLY: [i64; 5] = [
            gossamer_abi::rc::RC_KIND_STRUCT,
            1,
            0,
            1,
            gossamer_abi::rc::RC_CHILD_MAP << gossamer_abi::rc::RC_CHILD_KIND_SHIFT,
        ];
        // SAFETY: every value is built here and outlives the threads that read it.
        unsafe {
            let map = gos_rt_map_new(8, 8);
            for key in 0..64 {
                gos_rt_map_insert_i64_i64(map, key, key * 10);
            }
            let root = gos_rt_rc_alloc(8, MAP_ONLY.as_ptr());
            root.cast::<usize>().write(map.expose_provenance());
            gos_rt_rc_pin(root);
            let shared = &crate::c_abi::SyncRawPtr::new(map);
            std::thread::scope(|threads| {
                for _ in 0..3 {
                    threads.spawn(move || {
                        let map = shared.as_ptr();
                        for round in 0..2000 {
                            let key = round % 64;
                            let seen = gos_rt_map_get_i64(map, key);
                            assert!(
                                seen == key * 10 || (key == 7 && seen == -1),
                                "{key}: {seen}"
                            );
                        }
                    });
                }
                threads.spawn(move || {
                    gos_rt_map_insert_i64_i64(shared.as_ptr(), 7, -1);
                    assert_eq!(gos_rt_map_get_i64(shared.as_ptr(), 7), -1);
                });
            });
            assert_eq!(gos_rt_map_get_i64(map, 7), -1);
            assert_eq!(gos_rt_map_get_i64(map, 8), 80);
            assert_eq!(gos_rt_map_len(map), 64);
        }
    }

    // Two goroutines that each copy an element count its box at once.
    #[test]
    fn marking_a_vector_shared_reaches_the_boxes_its_elements_hold() {
        // One word: a boxed payload, held whatever the element's arm.
        static BOXED_FIELD: [i64; 5] = [RC_KIND_STRUCT_GUARDED, 1, -1, 0, 0];
        // SAFETY: every value is built here and used while live.
        unsafe {
            let words = [test_gos_str("left") as i64, test_gos_str("right") as i64];
            let boxed =
                crate::c_abi::rc::counted_words(&words, &crate::c_abi::rc::STRING_PAIR_META);
            let rows = gos_rt_vec_new_typed(8, vec_elem_kind::PRIMITIVE);
            crate::c_abi::vec::gos_rt_vec_set_elem_meta(rows, BOXED_FIELD.as_ptr());
            gos_rt_vec_push_i64(rows, boxed as i64);
            let shared = |count: u32| count & gossamer_abi::rc::header::SHARED_BIT != 0;
            assert!(!shared(rc_count_word(boxed.cast())));
            crate::c_abi::vec::gos_rt_vec_mark_shared(rows);
            assert!(shared(rc_count_word(boxed.cast())));
        }
    }
}
