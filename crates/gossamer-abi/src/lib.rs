//! Typed runtime ABI registry for the Gossamer compiler.
//!
//! A single source of truth for every `gos_rt_*` symbol's name and
//! C-ABI signature. Consumers (LLVM lowerer, Cranelift backend,
//! dispatch-consistency verifier) all derive their declarations from
//! this registry instead of maintaining parallel string arrays.

pub mod c_aggregate;
/// Reference-counting type-meta ABI (kind tags + blob layout) shared by
/// the MIR lowerer and the runtime.
pub mod format_pad;
pub mod int_range;
pub mod jit_carrier;
pub mod macos_deployment;
/// The symbols a native build gives the program's functions.
pub mod program_symbol;
pub mod rc;
/// ABI registry - the typed list of all `gos_rt_*` symbols.
pub mod registry;
pub mod static_storage;
pub mod string_layout;
/// Build targets parsed from their triples: OS, architecture, and C library.
pub mod target;
/// Core ABI types: [`AbiType`], [`AbiSig`], [`RuntimeEntry`].
pub mod types;

/// Bytes of the stack slot a compiled caller reserves for a borrowing
/// `GosVec` view that lives for one call: the header's size on a 64-bit
/// target, and room to spare on a 32-bit one.
pub const VEC_HEADER_BYTES: usize = 64;

/// Byte offset in a `GosVec` header of its flag byte.
pub const VEC_FLAGS_OFFSET: u64 = 21;

/// The flag-byte bit of a `GosVec` header a lazy iterator has watched: code
/// that grows or shrinks a vector inline calls `gos_rt_vec_note_mutation` when
/// it is set.
pub const VEC_SIDE_FLAG: u8 = 4;

/// The element kinds `gos_rt_vec_settle_narrow` takes: how a one-word element
/// narrows to the width its element type packs to.
pub mod narrow_elem {
    /// An unsigned integer, `char`, `bool`, or fieldless enum: its low bytes.
    pub const UNSIGNED: i64 = 0;
    /// A signed integer: its low bytes, read back sign-extended.
    pub const SIGNED: i64 = 1;
    /// An `f32`, carried in a word as the `f64` holding its value.
    pub const F32: i64 = 2;
}

/// The kinds of a JSON row plan's pieces: what follows the piece's literal
/// text. The compiler writes a plan as a string literal, so each kind is an
/// ASCII byte, and the runtime and the VM read it.
pub mod row {
    /// Nothing: the piece is its text alone.
    pub const TEXT: u8 = b't';
    /// A signed integer of up to 64 bits.
    pub const I64: u8 = b'i';
    /// An unsigned integer of up to 64 bits.
    pub const U64: u8 = b'u';
    /// A `bool`.
    pub const BOOL: u8 = b'b';
    /// A `String`, quoted and escaped.
    pub const STR: u8 = b's';
    /// A `Vec<String>`, as an array.
    pub const STRS: u8 = b'S';
    /// An `f64`, written as a `json::Value` tree writes one.
    pub const F64_TREE: u8 = b'd';
    /// An `f32` widened to `f64`, written as a `json::Value` tree writes one.
    pub const F32_TREE: u8 = b'f';

    /// The most text one piece carries: its length and one more is written as
    /// an ASCII byte that is never zero.
    pub const MAX_TEXT: usize = 126;
    /// Bytes that follow the plan in its literal, so a short text can be
    /// copied as one whole block.
    pub const PADDING: usize = 32;
}

/// The classes a lazy iterator hands its elements out under. The compiler names
/// one from the element type; the runtime copies and releases elements by it.
pub mod lazy_class {
    /// An integer of up to 64 bits, a `bool`, a `char`, or a fieldless enum.
    pub const WORD: u8 = 0;
    /// A float, as the bits of its `f64` value.
    pub const FLOAT: u8 = 1;
    /// A `String`.
    pub const STRING: u8 = 3;
    /// A counted copy of a struct, tuple, array, `Option`, or other element
    /// wider than a word, reached through its address.
    pub const AGGR_COUNTED: u8 = 4;
    /// A `Vec`: each pull is a vector of its own over shared storage.
    pub const VEC: u8 = 5;
    /// A `Map` or `BTreeMap`.
    pub const MAP: u8 = 6;
    /// A `Set` or `BTreeSet`.
    pub const SET: u8 = 7;
    /// A `Deque`, `Queue`, or `Stack`.
    pub const DEQUE: u8 = 8;
    /// A `MinHeap` or `MaxHeap`.
    pub const HEAP: u8 = 9;
    /// A counted node: an enum with payloads, a closure, an error, or a
    /// standard handle.
    pub const NODE: u8 = 10;
    /// A `Weak`.
    pub const WEAK: u8 = 11;
    /// A `json::Value`.
    pub const JSON: u8 = 12;
}

/// Tag byte introducing a nested tuple in a `gos_rt_tuple_format` /
/// `gos_rt_tuple_cmp` tag stream. The next byte is the nested tuple's
/// element count, followed by that many tags, recursively. A nested
/// tuple's slots are flattened into the parent's buffer, so the stream
/// is walked with separate tag and slot cursors.
pub const TUPLE_TAG_NESTED: u8 = 8;

/// `payload_kind` tag selecting rendering of an `Option` / `Result` payload
/// through the payload type's derived `fmt`, whose address travels alongside
/// the tag in `gos_rt_debug_option_fmt` / `gos_rt_debug_result_fmt`.
pub const DEBUG_PAYLOAD_ADT: u8 = 9;
/// Payload kind for a tuple: the word is its slot buffer and the companion
/// pointer addresses a tag stream opening with the nested marker and arity.
pub const DEBUG_PAYLOAD_TUPLE: u8 = 11;

/// Descriptor tag for a `Vec` / slice: the slot holds its handle and the
/// element's own descriptor follows this byte.
pub const DESC_VEC: u8 = 12;
/// Descriptor tag for a map: the slot holds its handle and the key's
/// descriptor follows this byte, then the value's.
pub const DESC_MAP: u8 = 13;
/// Descriptor tag for an `i64`-element set; the next byte is `1` for the
/// ordered spelling.
pub const DESC_SET_I64: u8 = 14;
/// Descriptor tag for a `String`-element set; the next byte is `1` for the
/// ordered spelling.
pub const DESC_SET_STR: u8 = 15;
/// Payload kind rendering an `Option` / `Result` payload through the
/// descriptor stream the companion pointer addresses.
pub const DEBUG_PAYLOAD_DESC: u8 = 12;
/// Payload kind for a unit payload: the arm carries no value and renders
/// as `()`, which is what `Result<(), E>` shows on its `Ok` side.
pub const DEBUG_PAYLOAD_UNIT: u8 = 13;
/// Payload kind for a `dyn::Value`: the word is the value's runtime handle,
/// rendered through the `DynValue` debug renderer (`gos_rt_dyn_format`), which
/// quotes string payloads the way the VM's Debug output does.
pub const DEBUG_PAYLOAD_DYN: u8 = 14;

/// Descriptor tag for a nested `Result`: the slot holds a pointer to the
/// two-word `[disc, payload]` pair, and the Ok arm's descriptor follows
/// this byte, then the Err arm's.
pub const DESC_RESULT: u8 = 16;
/// Descriptor tag for a nested `Option`, laid out as `DESC_RESULT` with
/// only the Some arm's descriptor following.
pub const DESC_OPTION: u8 = 17;
/// Descriptor tag for an `errors::Error`: the slot holds the error
/// pointer, rendered as the colon-joined cause chain `{}` shows.
pub const DESC_ERROR: u8 = 18;
/// Descriptor tag for a user struct or enum. Three bytes follow: the index
/// of the type's derived `fmt` in the formatter table passed alongside the
/// descriptor, whether that `fmt` takes the address of the value's slots (a
/// struct) rather than the slot word itself (an enum), and how many slots the
/// value occupies where it is stored inline, as a tuple field is.
pub const DESC_ADT: u8 = 19;

/// Ordering-descriptor tag for a user enum. Three bytes follow: whether the
/// value is stored inline as `[disc, payload]` rather than as a counted node
/// pointer, the variant count, and then, per variant, its field count
/// followed by that many field descriptors.
pub const DESC_ENUM: u8 = 21;
/// Ordering-descriptor tag for a field whose type is the enum the enclosing
/// [`DESC_ENUM`] describes, read through the same descriptor.
pub const DESC_SELF: u8 = 22;

/// Descriptor tag for a container whose elements live in the runtime - a
/// `Deque`, `Queue`, `Stack`, `MaxHeap`, or `MinHeap`. The slot holds the
/// handle; one byte follows naming which container (the `u32::MAX -`
/// offset of its sentinel `DefId`: 19, 28, 30, 31, 32), then the
/// element's own descriptor.
pub const DESC_CONTAINER: u8 = 23;

/// Descriptor tag for a fixed-size array stored inline. Four bytes follow -
/// the element count and how many slots one element spans, each a
/// little-endian `u16` - then the element's own descriptor once.
pub const DESC_ARRAY: u8 = 20;

/// Ordering-descriptor tag for a struct whose fields narrower than a word sit
/// at their own width. Two bytes follow - the words the value spans and its
/// leaf count - then, per leaf in field order with nested structs flattened,
/// the leaf's byte offset as a little-endian `u16` and its [`packed_leaf`]
/// kind.
pub const DESC_PACKED: u8 = 24;

/// Ordering-descriptor tag for a field of an enum node held in a heap box:
/// the field's slot is one word addressing the box, and the value's own
/// descriptor follows, laid out in the box as it would be inline.
pub const DESC_BOXED: u8 = 30;

/// Ordering-descriptor tag for a user enum stored by value: a discriminant
/// slot, then regions its variants share. One byte follows giving the region
/// count, then each region's slot span, then the variant count and, per
/// variant, its field count followed by, per field, the region it occupies
/// and the field's own descriptor.
pub const DESC_FLAT_ENUM: u8 = 27;

/// Ordering-descriptor tag for a field whose type is described further out:
/// an enum other than the innermost enclosing one, as mutually recursive
/// enums reach each other, or a struct that holds its own type in a
/// collection. Two bytes follow: how far back, as a little-endian `u16` byte
/// count from this tag, that type's entry begins.
pub const DESC_ENUM_REF: u8 = 28;

/// Ordering-descriptor tag for a `json::Value`: the slot holds its handle,
/// and two values are equal when they hold the same JSON, object entries in
/// any order.
pub const DESC_JSON: u8 = 29;

/// Descriptor tag for a `Frozen<T>`: the slot holds the address of the node
/// keeping the shared value, whose own descriptor follows this byte.
pub const DESC_FROZEN: u8 = 31;

/// Descriptor tag for a set of any other element. The slot holds its handle;
/// one byte follows naming how the set stores its elements ([`set_storage`]),
/// then the element's descriptor.
pub const DESC_SET: u8 = 34;

/// How a set a [`DESC_SET`] entry describes stores its elements.
pub mod set_storage {
    /// A `bool`, `char`, or float, one word each.
    pub const WORD: u8 = 0;
    /// The element's slots.
    pub const SLOTS: u8 = 1;
    /// The word addressing the element's counted node.
    pub const NODE: u8 = 2;
}

/// Comparison-descriptor tag for a type that has a hand-written `cmp` or `eq`.
/// [`DECLARED_ID_BYTES`] bytes follow, the type's number seven bits at a time
/// from the lowest, then the type's descriptor, which gives its size and
/// decides the comparison the type leaves out.
pub const DESC_DECLARED: u8 = 33;

/// How an order the program gives a type takes the two values it compares.
pub mod cmp_form {
    /// A function given the word that names each value.
    pub const WORD: i64 = 0;
    /// A function given the address of each value's slots.
    pub const ADDRESS: i64 = 1;
    /// The address of a description the runtime walks, in place of a function.
    pub const DESCRIBED: i64 = 2;
    /// No function: the values are `u64` / `usize` words.
    pub const UNSIGNED: i64 = 3;
    /// No function: the values are the bits of floats.
    pub const FLOAT: i64 = 4;
}

/// How many bytes the type number of a [`DESC_DECLARED`] entry takes.
pub const DECLARED_ID_BYTES: usize = 9;

/// The number that names the type `symbol` in a [`DESC_DECLARED`] entry: an
/// FNV-1a hash of the name, in the 63 bits such an entry has room for.
#[must_use]
pub fn declared_type_id(symbol: &str) -> u64 {
    let hash = symbol
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    hash & (u64::MAX >> 1)
}

/// The bytes of a [`DESC_DECLARED`] entry's type number.
#[must_use]
pub fn declared_id_bytes(id: u64) -> [u8; DECLARED_ID_BYTES] {
    std::array::from_fn(|i| ((id >> (7 * i)) & 0x7f) as u8)
}

/// Rendering tag for an `f32` leaf: the slot holds the value at double width,
/// and it renders with the shortest digits that read back as the
/// single-precision value. Only rendering streams carry it; an `f32` orders,
/// compares, and hashes as the word the float tag names.
pub const TUPLE_TAG_F32: u8 = 25;

/// Rendering tag for a unit leaf: the slot holds no value and renders `()`.
pub const TUPLE_TAG_UNIT: u8 = 26;

/// Leaf tag for an `i128`: two slots, the value's low word then its high
/// word, as a little-endian 128-bit store lays them.
pub const TUPLE_TAG_I128: u8 = 40;

/// Leaf tag for a `u128`, laid out as [`TUPLE_TAG_I128`].
pub const TUPLE_TAG_U128: u8 = 41;

/// The byte stride of a `Vec` element laid out packed across `words` words,
/// whose last field ends at byte `end`: `end` rounded up to a power of two
/// while that is under a word, so every field keeps its alignment from one
/// element to the next, and the whole words otherwise. Every tier and the
/// runtime lay a vector of packed values out with this stride.
#[must_use]
pub const fn packed_elem_stride(end: u32, words: u32) -> u32 {
    let bytes = end.next_power_of_two();
    if bytes < 8 { bytes } else { words * 8 }
}

/// How a [`DESC_PACKED`] leaf is stored and ordered.
pub mod packed_leaf {
    /// A signed integer in one byte.
    pub const I8: u8 = 0;
    /// An unsigned integer in one byte.
    pub const U8: u8 = 1;
    /// A signed integer in two bytes.
    pub const I16: u8 = 2;
    /// An unsigned integer in two bytes.
    pub const U16: u8 = 3;
    /// A signed integer in four bytes.
    pub const I32: u8 = 4;
    /// An unsigned integer in four bytes.
    pub const U32: u8 = 5;
    /// A signed integer in a word.
    pub const I64: u8 = 6;
    /// An unsigned integer in a word.
    pub const U64: u8 = 7;
    /// A float in a word, held as a double.
    pub const FLOAT: u8 = 8;
    /// A `bool` in one byte.
    pub const BOOL: u8 = 9;
    /// A `char` in four bytes.
    pub const CHAR: u8 = 10;
    /// A field other than a scalar, at a word boundary: the leaf is followed
    /// by the field's own descriptor, which orders the words at its offset.
    pub const NESTED: u8 = 11;
    /// An `Option` held in one word: zero for `None`, else the `Some`
    /// payload. The leaf is followed by the `Option`'s own descriptor, which
    /// orders the two-word carrier the word stands for.
    pub const NICHE: u8 = 12;
    /// A fieldless enum that has a hand-written `cmp` or `eq`. The leaf is
    /// followed by the [`U8`], [`U16`], [`U32`], or [`U64`] it is stored as,
    /// then by the descriptor of the discriminant as a whole word.
    pub const DECLARED: u8 = 13;
}

/// Runtime shims that invoke a gossamer callback through
/// `extern "C" fn(..) -> i128`, reading the callback's address from offset
/// zero of the closure env blob handed to the shim.
///
/// The two-word `[disc, payload]` carrier comes back in a vector register
/// under the Win64 ABI and in the integer-register pair under System V, so a
/// backend targeting Windows hands the runtime a vector-returning wrapper in
/// place of the callback's own address. Callbacks that answer `i64`, `bool`,
/// or `f64` agree on the register already and are not listed.
///
/// The sequence combinators are absent here and answered by
/// [`reads_carrier_from_callback`] instead: each has one shim per element
/// class, and which classes exist is the registry's to say.
pub const I128_CALLBACK_SHIMS: &[&str] = &[
    "gos_rt_fs_walk_dir_raw",
    "gos_rt_lazy_iter_filter_map_i64",
    "gos_rt_lazy_iter_filter_map",
    "gos_rt_lazy_iter_filter_map_str",
    "gos_rt_lazy_iter_map_carrier",
    "gos_rt_option_and_then",
    "gos_rt_option_or_else",
    "gos_rt_result_and_then",
    "gos_rt_result_or_else",
];

/// Sequence combinators whose callback answers the two-word carrier, named
/// without an element class. Every registry shim implementing one of these
/// reads a carrier back, whichever class its symbol carries.
const I128_CALLBACK_COMBINATORS: &[&str] = &["filter_map", "find_map", "map_carrier"];

/// A digest of every runtime entry's name and C-ABI signature: what code
/// compiled against one registry agrees with a runtime built from another
/// only when the two digests are equal. A host-runtime library carries the
/// digest of the compiler that built it, and its host compares it with its
/// own before calling in.
#[must_use]
pub fn registry_fingerprint() -> u64 {
    // FNV-1a: stable across builds and platforms, unlike `DefaultHasher`.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for entry in registry::REGISTRY {
        feed(entry.name.as_bytes());
        for param in entry.sig.params {
            feed(format!("{param:?}").as_bytes());
        }
        feed(format!("{:?}", entry.sig.ret).as_bytes());
        feed(&[u8::from(entry.unwinds), u8::from(entry.noreturn)]);
    }
    hash
}

/// Whether `name` invokes a gossamer callback that answers the two-word
/// `[disc, payload]` carrier, so a Win64 backend must hand the runtime a
/// vector-returning wrapper in place of the callback's own address.
///
/// A combinator shim is recognised through its registry entry rather than by
/// spelling, so a class the registry gains is covered the moment it is
/// declared. See [`I128_CALLBACK_SHIMS`].
#[must_use]
pub fn reads_carrier_from_callback(name: &str) -> bool {
    if I128_CALLBACK_SHIMS.contains(&name) {
        return true;
    }
    // Every combinator shim is spelled under this prefix, so a name outside
    // it needs no registry lookup.
    if !name.starts_with("gos_rt_iter_") {
        return false;
    }
    registry::lookup(name).is_some_and(|entry| {
        entry
            .combinator
            .is_some_and(|abi| I128_CALLBACK_COMBINATORS.contains(&abi.combinator))
    })
}

/// Content-keyed map and set entry points that take a key. Each reads the key's
/// slots through the layout descriptor that follows it, so every backend passes
/// the key by address: an aggregate's own storage, or a slot holding a one-word
/// value such as a `Vec` or `String` pointer, or a two-word `Option` carrier.
pub const SKEY_BY_ADDRESS: &[&str] = &[
    "gos_rt_map_contains_skey",
    "gos_rt_map_get_or_skey",
    "gos_rt_map_get_skey_opt",
    "gos_rt_map_inc_skey",
    "gos_rt_map_insert_skey",
    "gos_rt_map_insert_skey_opt",
    "gos_rt_map_or_insert_skey",
    "gos_rt_map_pop_skey",
    "gos_rt_map_range_skey",
    "gos_rt_map_range_ekey",
    "gos_rt_set_contains_skey",
    "gos_rt_set_insert_skey",
    "gos_rt_set_remove_skey",
    "gos_rt_set_range_skey",
    "gos_rt_set_range_ekey",
];

/// Whether `name` is a content-keyed entry point whose second argument, the
/// key, crosses by address. See [`SKEY_BY_ADDRESS`].
#[must_use]
pub fn takes_key_by_address(name: &str) -> bool {
    SKEY_BY_ADDRESS.contains(&name)
}

/// Ordered-container pushes whose second argument, the element, crosses as
/// the address of its slots: the store copies its own stride from it, and the
/// sift compares through the descriptor that follows.
pub const ELEM_BY_ADDRESS: &[&str] = &["gos_rt_bheap_max_push_desc", "gos_rt_bheap_min_push_desc"];

/// Whether `name` takes its element by address. See [`ELEM_BY_ADDRESS`].
#[must_use]
pub fn takes_elem_by_address(name: &str) -> bool {
    ELEM_BY_ADDRESS.contains(&name)
}

/// Which check failed, the first argument of `gos_rt_panic_check`: a vector
/// index out of bounds, or an integer operation that overflowed.
pub mod check_fail {
    /// A `Vec` index outside `[0, len)`; the vector and index follow.
    pub const INDEX: i64 = 0;
    /// An `+` whose result does not fit its type.
    pub const ADD: i64 = 1;
    /// A `-` whose result does not fit its type.
    pub const SUBTRACT: i64 = 2;
    /// A `*` whose result does not fit its type.
    pub const MULTIPLY: i64 = 3;
}

/// Runtime entry points one of whose arguments is the address of a registered
/// reference-count meta blob, paired with that argument's position. The MIR
/// names the blob by its symbol in a string constant, and a back end passes
/// the blob's address there rather than the text.
pub const META_SYMBOL_ARGS: &[(&str, usize)] = &[
    ("gos_rt_drop_box_new", 1),
    ("gos_rt_vec_set_slots_owned", 3),
];

/// The position of `name`'s meta-blob argument. See [`META_SYMBOL_ARGS`].
#[must_use]
pub fn meta_symbol_arg(name: &str) -> Option<usize> {
    META_SYMBOL_ARGS
        .iter()
        .find_map(|&(entry, index)| (entry == name).then_some(index))
}

/// Runtime registration shims that store a gossamer handler's address and
/// later invoke it as `extern "C" fn(..) -> i128`, paired with the position
/// of the address argument in the shim's signature. Same carrier-register
/// rule as [`I128_CALLBACK_SHIMS`], reached through a stored handler rather
/// than an env blob.
pub const I128_HANDLER_REGISTRATIONS: &[(&str, usize)] = &[
    ("gos_rt_http2_bind_and_run_h2c", 2),
    ("gos_rt_http_serve", 2),
    ("gos_rt_http_serve_tls", 4),
    ("gos_rt_http_serve_tls_live", 3),
    ("gos_rt_http_server_serve", 2),
    ("gos_rt_httptest_record", 4),
    ("gos_rt_middleware_new", 1),
    ("gos_rt_middleware_new_kind", 1),
    ("gos_rt_router_add", 4),
    ("gos_rt_router_add_fn", 3),
    ("gos_rt_router_delete", 3),
    ("gos_rt_router_delete_fn", 2),
    ("gos_rt_router_get", 3),
    ("gos_rt_router_get_fn", 2),
    ("gos_rt_router_head", 3),
    ("gos_rt_router_head_fn", 2),
    ("gos_rt_router_options", 3),
    ("gos_rt_router_options_fn", 2),
    ("gos_rt_router_patch", 3),
    ("gos_rt_router_patch_fn", 2),
    ("gos_rt_router_post", 3),
    ("gos_rt_router_post_fn", 2),
    ("gos_rt_router_put", 3),
    ("gos_rt_router_put_fn", 2),
];

pub use registry::{
    REGISTRY, all_llvm_declarations, answers_counted_element, answers_counted_payload,
    combinator_abi_of, combinator_crossings, combinator_symbol, lookup, mints_owned_node,
    mints_owned_result, mints_owned_string, mints_owned_vec, returns_fresh_aggregate,
};
pub use types::{AbiSig, AbiType, CombinatorAbi, ElemClass, Ownership, RuntimeEntry, Tier};

/// The overflow-checked runtime entry for an integer shim, for the build
/// profiles in which `+` and `*` panic on overflow. `sum` and `product` over
/// integers, and an open `start..` range stepping past its type, follow the
/// same rule as the operators they are built from.
#[must_use]
pub fn checked_integer_entry(name: &str) -> Option<&'static str> {
    match name {
        "gos_rt_lazy_iter_range_from_i64" => Some("gos_rt_lazy_iter_range_from_i64_checked"),
        "gos_rt_iter_sum_i64" => Some("gos_rt_iter_sum_i64_checked"),
        "gos_rt_iter_product_i64" => Some("gos_rt_iter_product_i64_checked"),
        "gos_rt_lazy_iter_sum_i64" => Some("gos_rt_lazy_iter_sum_i64_checked"),
        "gos_rt_lazy_iter_product_i64" => Some("gos_rt_lazy_iter_product_i64_checked"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A combinator shim exists once per element class, so recognising the
    /// carrier crossing by spelling loses whichever class nobody wrote down.
    /// The registry is what knows the classes, and the answer follows it.
    #[test]
    fn every_element_class_of_a_carrier_combinator_reads_a_carrier() {
        for combinator in I128_CALLBACK_COMBINATORS {
            let shims: Vec<&str> = registry::REGISTRY
                .iter()
                .filter(|entry| {
                    entry
                        .combinator
                        .is_some_and(|abi| abi.combinator == *combinator)
                })
                .map(|entry| entry.name)
                .collect();
            assert_eq!(
                shims.len(),
                3,
                "{combinator} has one shim per element class: {shims:?}"
            );
            for name in shims {
                assert!(
                    reads_carrier_from_callback(name),
                    "{name} answers a carrier and needs the Win64 wrapper"
                );
            }
        }
    }

    /// A back end passes a meta blob's address at the listed position, so the
    /// entry point must exist and declare a pointer there.
    #[test]
    fn every_meta_symbol_argument_is_a_declared_pointer() {
        for &(name, index) in META_SYMBOL_ARGS {
            let entry = lookup(name).unwrap_or_else(|| panic!("{name} is not registered"));
            assert_eq!(
                entry.sig.params.get(index),
                Some(&types::AbiType::Ptr),
                "{name} takes its meta blob at argument {index}"
            );
        }
        assert_eq!(meta_symbol_arg("gos_rt_vec_set_slots_owned"), Some(3));
        assert_eq!(meta_symbol_arg("gos_rt_lazy_iter_map_aggr"), None);
    }

    /// A callback that answers a word agrees on the register already, so
    /// wrapping it would hand the runtime a vector register it never reads.
    #[test]
    fn a_word_answering_callback_reads_no_carrier() {
        assert!(!reads_carrier_from_callback("gos_rt_iter_map_ptr_i64"));
        assert!(!reads_carrier_from_callback("gos_rt_iter_filter_i64"));
    }

    #[test]
    fn win64_marshals_fat_i128_across_the_ffi_boundary() {
        // A scalar `i128` by value has no stable `extern "C"` ABI on Win64
        // (llc uses a GP register pair; rustc uses a by-pointer arg + a
        // `<16 x i8>` return). The Windows declaration must therefore render a
        // Fat `i128` argument as `ptr` and a Fat `i128` return as `<16 x i8>`,
        // matching the call-site marshalling. SysV keeps bare `i128`.
        let entry =
            lookup("gos_rt_result_default_with").expect("gos_rt_result_default_with is registered");
        assert_eq!(entry.sig.ret, types::AbiType::I64);
        assert_eq!(entry.sig.params[0], types::AbiType::I128);

        let win = entry.llvm_declare_for(true);
        assert!(
            win.contains("@gos_rt_result_default_with(ptr,"),
            "Win64 must pass a Fat i128 argument by pointer: {win}"
        );
        assert!(
            !win.contains("i128"),
            "Win64 declaration must not contain a bare i128: {win}"
        );

        let sysv = lookup("gos_rt_result_new")
            .expect("gos_rt_result_new is registered")
            .llvm_declare_for(false);
        assert!(
            sysv.starts_with("declare i128 @gos_rt_result_new("),
            "SysV must keep the bare i128 return: {sysv}"
        );
        let win_ret = lookup("gos_rt_result_new").unwrap().llvm_declare_for(true);
        assert!(
            win_ret.starts_with("declare <16 x i8> @gos_rt_result_new("),
            "Win64 must return a Fat i128 in a 16-byte vector register: {win_ret}"
        );
    }

    #[test]
    fn registry_is_sorted() {
        let names: Vec<&str> = REGISTRY.iter().map(|e| e.name).collect();

        let mut sorted = names.clone();
        sorted.sort_unstable();

        if let Some((idx, (actual, expected))) = names
            .iter()
            .zip(sorted.iter())
            .enumerate()
            .find(|(_, (a, b))| a != b)
        {
            panic!("REGISTRY out of order at index {idx}: found {actual:?}, expected {expected:?}");
        }
    }

    #[test]
    fn registry_no_duplicates() {
        let mut names: Vec<&str> = REGISTRY.iter().map(|e| e.name).collect();
        let orig_len = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(orig_len, names.len(), "REGISTRY contains duplicate entries");
    }

    #[test]
    fn all_names_have_gos_rt_prefix() {
        for entry in REGISTRY {
            assert!(
                entry.name.starts_with("gos_rt_"),
                "entry {:?} does not start with gos_rt_",
                entry.name
            );
        }
    }

    #[test]
    fn llvm_declare_round_trips() {
        for entry in REGISTRY {
            let decl = entry.llvm_declare();
            assert!(
                decl.starts_with("declare "),
                "malformed declare for {}: {}",
                entry.name,
                decl
            );
            assert!(
                decl.contains(&format!("@{}", entry.name)),
                "declare does not contain symbol name for {0}: {1}",
                entry.name,
                decl
            );
        }
    }

    #[test]
    fn registry_size_sanity() {
        assert!(
            REGISTRY.len() > 200,
            "only {} entries - registry likely truncated",
            REGISTRY.len()
        );
    }

    #[test]
    fn void_return_only_for_void_type() {
        use AbiType::Void;
        for entry in REGISTRY {
            if entry.sig.ret == Void {
                let decl = entry.llvm_declare();
                assert!(
                    decl.starts_with("declare void "),
                    "void return type must produce 'declare void' for {0}: {1}",
                    entry.name,
                    decl
                );
            }
        }
    }

    #[test]
    fn docs_field_is_non_empty() {
        for entry in REGISTRY {
            assert!(
                !entry.docs.is_empty(),
                "entry {0} has an empty docs field",
                entry.name
            );
        }
    }

    #[test]
    fn tier_field_coverage() {
        use types::Tier;
        let both = REGISTRY.iter().filter(|e| e.tier == Tier::Both).count();
        let cl = REGISTRY
            .iter()
            .filter(|e| e.tier == Tier::Cranelift)
            .count();
        let ll = REGISTRY.iter().filter(|e| e.tier == Tier::Llvm).count();
        assert!(both >= 30, "expected >=30 Both-tier entries, got {both}");
        assert!(cl >= 100, "expected >=100 Cranelift-tier entries, got {cl}");
        assert!(ll >= 1, "expected >=1 Llvm-tier entries, got {ll}");
        assert_eq!(
            both + cl + ll,
            REGISTRY.len(),
            "every entry must have a tier"
        );
    }
}
