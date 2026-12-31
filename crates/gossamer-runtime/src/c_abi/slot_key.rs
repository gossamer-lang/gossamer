//! The counted words an aggregate's flat slots hold, and the comparator a
//! container reaches its key type's own `cmp` through.
//!
//! A container that keys by an aggregate's slots holds one share of every
//! `String`, `Vec`, and node those slots point at, and gives it back when the
//! entry dies. An ordered container whose key type writes its own `cmp` calls
//! that comparator on the same slots.

use std::cmp::Ordering;

use parking_lot::Mutex;

/// How a counted word inside an aggregate's slots takes and gives back a
/// share.
#[derive(Clone, Copy)]
pub(crate) enum CountedWord {
    /// A `String` or a node: reference counted.
    Rc,
    /// A `Vec`: its own share count.
    Vec,
    /// The copy blob a carrier's payload word points at: reference counted
    /// when the word names one.
    Blob,
}

/// The per-slot part of a key descriptor, one character per slot of the key:
/// `s` a scalar word, `S` a `String`, `V` a `Vec` of plain bytes, `E` a `Vec`
/// of strings or aggregates, `B` the word of a payload boxed in a copy blob,
/// and `R` a counted node keyed by the content of the record it holds (a value
/// of a type with `impl Drop`).
/// The layouts the `B` slots point at and the element layouts of the `E`
/// slots follow a `|`, one parenthesised descriptor per such slot in slot
/// order.
pub(crate) fn desc_slots(desc: &[u8]) -> &[u8] {
    desc.split(|&c| c == b'|').next().unwrap_or(desc)
}

/// The bytes the slots a key descriptor string describes occupy.
///
/// # Safety
/// `desc` is null or a live descriptor string.
pub(crate) unsafe fn desc_width(desc: *const std::ffi::c_char) -> usize {
    if desc.is_null() {
        return 0;
    }
    // SAFETY: `desc` is non-null (checked above) and a live string (this `unsafe fn`'s contract).
    desc_slots(unsafe { crate::c_abi::gos_str_arg_bytes(desc) }).len() * 8
}

/// The bytes one element described by `desc` takes in a `Vec`: its slots, or
/// less for a packed value whose fields end inside its one word
/// ([`gossamer_abi::packed_elem_stride`]).
pub(crate) fn desc_elem_stride(desc: &[u8]) -> usize {
    let slots = desc_slots(desc).len().max(1);
    if slots != 1 {
        return slots * 8;
    }
    let end = desc_boxed(desc)
        .first()
        .filter(|_| desc.first() == Some(&b'P'))
        .and_then(|leaves| crate::c_abi::map::packed_key_end(leaves));
    end.map_or(8, |end| gossamer_abi::packed_elem_stride(end, 1) as usize)
}

/// [`desc_elem_stride`] of a descriptor string.
///
/// # Safety
/// `desc` is null or a live descriptor string.
pub(crate) unsafe fn desc_str_elem_stride(desc: *const std::ffi::c_char) -> usize {
    if desc.is_null() {
        return 8;
    }
    // SAFETY: `desc` is non-null (checked above) and a live string (this `unsafe fn`'s contract).
    desc_elem_stride(unsafe { crate::c_abi::gos_str_arg_bytes(desc) })
}

/// The descriptors of the payloads the `B` slots of `desc` point at, in slot
/// order.
pub(crate) fn desc_boxed(desc: &[u8]) -> Vec<&[u8]> {
    let Some(bar) = desc.iter().position(|&c| c == b'|') else {
        return Vec::new();
    };
    let rest = &desc[bar + 1..];
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, &c) in rest.iter().enumerate() {
        match c {
            b'(' => {
                if depth == 0 {
                    start = i + 1;
                }
                depth += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    out.push(&rest[start..i]);
                }
            }
            _ => {}
        }
    }
    out
}

/// One slot of a key that can hold a counted word.
pub(crate) struct OwnedSlot {
    /// The slot's index in the key.
    pub(crate) word: usize,
    /// The descriptor letter of what the slot holds.
    pub(crate) letter: u8,
    /// For the payload of a `Result`: the discriminant under which the slot
    /// holds this, and the discriminant's slot.
    gate: Option<(i64, usize)>,
}

impl OwnedSlot {
    /// The kind a `Vec` of such keys frees this slot's word as, if it is
    /// counted.
    pub(crate) fn child(&self) -> Option<crate::c_abi::vec::VecSlotChild> {
        use crate::c_abi::vec::vec_elem_kind;
        let kind = match self.letter {
            b'S' => vec_elem_kind::STRING,
            b'V' | b'U' | b'F' | b'E' => vec_elem_kind::VEC,
            b'B' | b'N' | b'R' | b'T' | b'0'..=b'9' => vec_elem_kind::RC_NODE,
            _ => return None,
        };
        let (gate, disc_word) = self.gate.unwrap_or((-1, 0));
        Some(crate::c_abi::vec::VecSlotChild::new(
            gate, disc_word, self.word, kind,
        ))
    }

    /// Whether the key whose slot `index` reads as `word_of(index)` holds
    /// this slot's value.
    pub(crate) fn is_live(&self, word_of: impl Fn(usize) -> i64) -> bool {
        self.gate.is_none_or(|(gate, disc)| word_of(disc) == gate)
    }
}

/// The slots of a key laid out as `desc` that can hold a counted word. The
/// payload slot of a `Result` (`Xx`) appears once per variant, each under its
/// discriminant.
pub(crate) fn owned_slots(desc: &[u8]) -> Vec<OwnedSlot> {
    let mut boxed = desc_boxed(desc).into_iter();
    let mut out = Vec::new();
    for (word, &letter) in desc_slots(desc).iter().enumerate() {
        match letter {
            b'X' => {
                let variants = boxed.next().map(desc_boxed).unwrap_or_default();
                for (disc, layout) in variants.iter().enumerate() {
                    if let Some(&letter) = desc_slots(layout).first() {
                        out.push(OwnedSlot {
                            word: word + 1,
                            letter,
                            gate: Some((disc as i64, word)),
                        });
                    }
                }
            }
            b'x' => {}
            _ => {
                if matches!(letter, b'B' | b'N' | b'R' | b'T' | b'E' | b'P') {
                    boxed.next();
                }
                out.push(OwnedSlot {
                    word,
                    letter,
                    gate: None,
                });
            }
        }
    }
    out
}

/// The slot children of a `Vec` whose elements are keys laid out as `desc`.
pub(crate) fn slot_children(desc: &[u8]) -> Vec<crate::c_abi::vec::VecSlotChild> {
    owned_slots(desc)
        .iter()
        .filter_map(OwnedSlot::child)
        .collect()
}

/// A boxed payload's descriptor and the blob layout built for it.
type BoxedMeta = (Box<[u8]>, &'static [i64]);

/// The layout of a blob rebuilt from a stored key for the boxed payload
/// `desc`: the strings, sequences, and boxed payloads its slots own. A blob
/// holds its layout for its whole life, so each one is built once and kept.
pub(crate) fn boxed_blob_meta(desc: &[u8]) -> *const i64 {
    // A program spells a handful of boxed key layouts, so a list serves.
    static METAS: Mutex<Vec<BoxedMeta>> = Mutex::new(Vec::new());
    let mut metas = METAS.lock();
    if let Some((_, meta)) = metas.iter().find(|(key, _)| **key == *desc) {
        return meta.as_ptr();
    }
    let children: Vec<[i64; 4]> = slot_children(desc)
        .iter()
        .map(crate::c_abi::vec::VecSlotChild::words)
        .collect();
    let mut meta = vec![
        gossamer_abi::rc::RC_KIND_SLOT_CHILDREN,
        children.len() as i64,
    ];
    meta.extend(children.into_iter().flatten());
    let meta: &'static [i64] = Box::leak(meta.into_boxed_slice());
    metas.push((desc.into(), meta));
    meta.as_ptr()
}

/// The word at `index` of a slot buffer, as a pointer.
fn word_at(slots: &[u8], index: usize) -> *mut u8 {
    let bytes = slots
        .get(index * 8..index * 8 + 8)
        .and_then(|b| <[u8; 8]>::try_from(b).ok())
        .unwrap_or_default();
    // A slot is eight bytes wide on every target, while a pointer is the
    // target's own width: read the word, then narrow it.
    let word = u64::from_le_bytes(bytes);
    std::ptr::with_exposed_provenance_mut(usize::try_from(word).unwrap_or_default())
}

/// The counted words `slots` holds: the node of an enum value, or each
/// `String` and `Vec` field the descriptor names.
pub(crate) fn counted_words(
    slots: &[u8],
    desc: Option<&[u8]>,
    node_value: bool,
) -> Vec<(*mut u8, CountedWord)> {
    if node_value {
        let node = word_at(slots, 0);
        return if node.is_null() {
            Vec::new()
        } else {
            vec![(node, CountedWord::Rc)]
        };
    }
    let Some(desc) = desc else {
        return Vec::new();
    };
    let disc = |index: usize| word_at(slots, index).expose_provenance() as i64;
    owned_slots(desc)
        .iter()
        .filter(|slot| slot.is_live(disc))
        .filter_map(|slot| {
            let kind = match slot.letter {
                b'V' | b'U' | b'F' | b'E' => CountedWord::Vec,
                b'B' | b'N' => CountedWord::Blob,
                // A string is counted. So is the node holding the record of a
                // value with `impl Drop`, and an enum's node: the container
                // has one reference to it.
                b'S' | b'R' | b'T' | b'0'..=b'9' => CountedWord::Rc,
                _ => return None,
            };
            Some((word_at(slots, slot.word), kind))
        })
        .filter(|(word, _)| !word.is_null())
        .collect()
}

/// Takes a share of every counted word `slots` holds.
///
/// # Safety
/// `slots` holds live words of the shapes `desc` names.
pub(crate) unsafe fn retain_slots(slots: &[u8], desc: Option<&[u8]>, node_value: bool) {
    for (word, kind) in counted_words(slots, desc, node_value) {
        match kind {
            // SAFETY: `word` is a counted node the slots hold live (this `unsafe fn`'s contract),
            // and the container takes a share of it.
            CountedWord::Rc => unsafe { crate::c_abi::rc::gos_rt_rc_retain(word) },
            // SAFETY: `word` is a counted `Vec` the slots hold live (this `unsafe fn`'s
            // contract), and the container takes a share of it.
            CountedWord::Vec => unsafe { crate::c_abi::gos_rt_vec_retain(word.cast()) },
            // SAFETY: `word` is a live payload word (this `unsafe fn`'s contract); a copy blob it
            // names gains the container's share.
            CountedWord::Blob => unsafe {
                if crate::c_abi::rc::copy_blob::is_copy_blob(word) {
                    crate::c_abi::rc::gos_rt_rc_retain(word);
                }
            },
        }
    }
}

/// Gives back a share of every counted word `slots` holds.
///
/// # Safety
/// As [`retain_slots`], for a share this container took.
pub(crate) unsafe fn release_slots(slots: &[u8], desc: Option<&[u8]>, node_value: bool) {
    for (word, kind) in counted_words(slots, desc, node_value) {
        match kind {
            // SAFETY: `word` is a counted node holding a share this container took (this `unsafe
            // fn`'s contract).
            CountedWord::Rc => unsafe { crate::c_abi::rc::gos_rt_rc_release(word) },
            // SAFETY: `word` is a counted `Vec` holding a share this container took (this `unsafe
            // fn`'s contract).
            CountedWord::Vec => unsafe { crate::c_abi::map::gos_rt_vec_free(word.cast()) },
            // SAFETY: `word` is a payload word whose copy blob holds a share this container took
            // (this `unsafe fn`'s contract).
            CountedWord::Blob => unsafe {
                if crate::c_abi::rc::copy_blob::is_copy_blob(word) {
                    crate::c_abi::rc::gos_rt_rc_release(word);
                }
            },
        }
    }
}

/// How a [`UserCmp`] takes the two values it orders.
#[derive(Clone, Copy, Debug, PartialEq)]
enum CmpForm {
    /// A function given the word that names each value.
    Word,
    /// A function given the address of each value's slots.
    Address,
    /// Not a function: a description of the values, walked to order them,
    /// for a key that holds a value with a hand-written `cmp`.
    Described,
}

/// An order the program gives a key type, by a `cmp` it writes for the type
/// or for a type inside it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct UserCmp {
    address: usize,
    form: CmpForm,
}

impl UserCmp {
    /// The comparator at `address`, taking its values in the form numbered
    /// `form` ([`gossamer_abi::cmp_form`]), or `None` for a null one.
    pub(crate) fn new(address: usize, form: i64) -> Option<Self> {
        let form = match form {
            gossamer_abi::cmp_form::WORD => CmpForm::Word,
            gossamer_abi::cmp_form::DESCRIBED => CmpForm::Described,
            _ => CmpForm::Address,
        };
        (address != 0).then_some(Self { address, form })
    }

    /// Whether the comparator takes its values by the address of their slots.
    pub(crate) fn takes_address(self) -> bool {
        self.form != CmpForm::Word
    }

    /// Orders two values by the addresses of their slots.
    ///
    /// # Safety
    /// The comparator takes its values by address, and both addresses hold
    /// one.
    pub(crate) unsafe fn order_addresses(self, a: *const u8, b: *const u8) -> Ordering {
        if self.form == CmpForm::Described {
            let tags: *const u8 = std::ptr::with_exposed_provenance(self.address);
            // SAFETY: `tags` is the compiler-emitted description of the values
            // `a` and `b` hold (contract).
            let sign = unsafe {
                crate::c_abi::desc_cmp::compare_desc(
                    a,
                    b,
                    tags,
                    &mut 0,
                    crate::c_abi::desc_cmp::CmpStorage::Inline,
                    None,
                )
            };
            return sign.cmp(&0);
        }
        type ByAddress = unsafe extern "C-unwind" fn(*const u8, *const u8) -> i64;
        // SAFETY: the address is the comparator the program compiled for
        // this type, which takes its two aggregates by address.
        let cmp: ByAddress =
            unsafe { std::mem::transmute(crate::c_abi::code_address(self.address)) };
        // SAFETY: `a` and `b` hold values of the comparator's type (contract).
        crate::c_abi::recorded_panic::compare_recording(|| unsafe { cmp(a, b) }).cmp(&0)
    }

    /// Orders two keys whose value is one word.
    ///
    /// # Safety
    /// As [`UserCmp::order`], for a key the comparator takes by value.
    pub(crate) unsafe fn order_word(self, a: i64, b: i64) -> Ordering {
        if self.form == CmpForm::Described {
            // SAFETY: each address holds the one word that is the key (contract).
            return unsafe {
                self.order_addresses((&raw const a).cast::<u8>(), (&raw const b).cast::<u8>())
            };
        }
        type ByWord = unsafe extern "C-unwind" fn(i64, i64) -> i64;
        // SAFETY: the address is the comparator the program compiled for this
        // key type, which takes a one-word key by value.
        let cmp: ByWord = unsafe { std::mem::transmute(crate::c_abi::code_address(self.address)) };
        // SAFETY: `cmp` is the program's comparator for this key type, taking its one-word keys
        // by value (this `unsafe fn`'s contract).
        crate::c_abi::recorded_panic::compare_recording(|| unsafe { cmp(a, b) }).cmp(&0)
    }

    /// Orders two keys by their stored slots.
    ///
    /// # Safety
    /// The slots hold the key type the comparator was compiled for.
    pub(crate) unsafe fn order(self, a: &[u8], b: &[u8]) -> Ordering {
        if self.takes_address() {
            // SAFETY: `a` and `b` are live slots of the comparator's key type (contract).
            return unsafe { self.order_addresses(a.as_ptr(), b.as_ptr()) };
        }
        let word = |slots: &[u8]| -> i64 {
            slots
                .get(0..8)
                .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
                .map_or(0, i64::from_le_bytes)
        };
        // SAFETY: the comparator takes its one-word keys by value (checked above).
        unsafe { self.order_word(word(a), word(b)) }
    }
}
