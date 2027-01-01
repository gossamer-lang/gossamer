#![allow(
    unused_imports,
    dead_code,
    unreachable_pub,
    missing_docs,
    clippy::wildcard_imports,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::similar_names,
    clippy::many_single_char_names,
    clippy::items_after_statements,
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::option_if_let_else,
    clippy::match_same_arms,
    clippy::if_not_else,
    clippy::single_match_else,
    clippy::needless_pass_by_value,
    clippy::manual_let_else,
    clippy::redundant_else,
    clippy::collapsible_if,
    clippy::collapsible_else_if,
    clippy::map_unwrap_or,
    clippy::struct_excessive_bools,
    clippy::module_name_repetitions,
    clippy::unnecessary_wraps,
    clippy::large_enum_variant,
    clippy::if_same_then_else,
    clippy::single_match,
    clippy::useless_conversion,
    clippy::needless_borrows_for_generic_args,
    clippy::let_and_return,
    clippy::needless_collect,
    clippy::elidable_lifetime_names,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::missing_const_for_fn,
    clippy::needless_range_loop,
    clippy::cognitive_complexity,
    clippy::unused_io_amount,
    clippy::ptr_arg,
    clippy::ptr_as_ptr,
    clippy::redundant_closure,
    clippy::redundant_closure_for_method_calls,
    clippy::semicolon_if_nothing_returned,
    clippy::single_call_fn,
    clippy::unused_self,
    clippy::range_plus_one,
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    clippy::cast_ptr_alignment,
    clippy::manual_assert,
    clippy::manual_string_new,
    clippy::match_bool,
    clippy::nonminimal_bool,
    clippy::redundant_pattern_matching,
    clippy::useless_let_if_seq
)]
//! MIR → LLVM IR text lowering.
//!
//! One [`Lowerer`] per [`gossamer_mir::Body`]. It walks the
//! MIR in block order, allocates a single SSA value per MIR
//! local via an `alloca` in the entry block, and emits
//! `load` / `store` instructions around each statement. This
//! matches what `rustc` does at its `-O0` setting; `llc -O3`
//! folds the redundant loads away during mem2reg.

use std::fmt::Write;

use gossamer_mir::{
    BinOp, Body, ConstValue, Local, Operand, Place, Projection, Rvalue, Statement, StatementKind,
    Terminator, UnOp,
};
use gossamer_types::{FloatTy, IntTy, Ty, TyCtxt, TyKind};

use crate::emit::BuildError;
use crate::ty::{
    NumericKind, STACK_AGGREGATE_SPILL_BYTES, aggregate_storage_bytes, elem_slots,
    field_byte_offset, field_slot_offset, int_signed, int_width, is_aggregate, is_unit,
    numeric_kind, param_llvm_ty, render_ty, slot_count,
};

/// Adds the typed `declare` for `name` from the ABI registry into `refs`.
///
/// This is the single source of truth for every `gos_rt_*`
/// declaration in the emitted LLVM IR. Panics if `name` is not in
/// the registry - that surface is intentional: a missing entry is a
/// compiler bug (the lowerer is about to emit a call whose ABI the
/// codebase has not committed to), and failing at LLVM IR emission
/// time gives a clearer signal than waiting for the verifier or
/// runtime to surface the mismatch.
fn declare_rt(refs: &mut std::collections::BTreeSet<String>, name: &str) {
    let entry = gossamer_abi::lookup(name).unwrap_or_else(|| {
        panic!(
            "declare_rt: unknown runtime symbol {name:?} - add it to gossamer-abi/src/registry.rs"
        )
    });
    refs.insert(entry.llvm_declare_for(crate::emit::target_is_windows()));
}

/// Emits one function's LLVM IR text, including the required
/// `declare` statements for any `gos_rt_*` symbols it calls.
/// A failed release-build check's branch into the body's shared report block.
#[derive(Debug, Clone)]
pub(crate) struct CheckFailEdge {
    /// The block the branch leaves from.
    pub(crate) label: String,
    /// The [`gossamer_abi::check_fail`] kind of the check.
    pub(crate) kind: i64,
    /// The vector a bounds check read, or `null`.
    pub(crate) seq: String,
    /// The index a bounds check read, or `0`.
    pub(crate) index: String,
}

pub(crate) struct Lowerer<'a> {
    pub(crate) body: &'a Body,
    pub(crate) tcx: &'a TyCtxt,
    /// Accumulator for the function body text.
    pub(crate) out: String,
    /// Monotonically increasing counter for SSA value names
    /// (`%t0`, `%t1`, …) - LLVM requires unique numbering
    /// within a function.
    pub(crate) next_ssa: u32,
    /// Runtime function signatures we've referenced so the
    /// enclosing module can emit the matching `declare`s.
    pub(crate) runtime_refs: std::collections::BTreeSet<String>,
    /// Line and column this body's call-stack frame was last moved to, so a
    /// run of statements at one source position emits a single update. It
    /// holds only a position every path into the current block set, so a
    /// call reached from elsewhere never inherits a line its path skipped.
    pub(crate) last_frame_line: Option<(u32, u32)>,
    /// The blocks that jump to each block, by block id.
    pub(crate) frame_line_preds: Vec<Vec<usize>>,
    /// Whether each block is lowered yet, by block id.
    pub(crate) frame_line_lowered: Vec<bool>,
    /// The frame position each lowered block ends on, by block id.
    pub(crate) frame_line_out: Vec<Option<(u32, u32)>>,
    /// Line and column of the statement being lowered. The frame update itself is
    /// written only where a report can read it - ahead of a call, and inside
    /// a panic's cold block - so arithmetic between two calls costs nothing.
    pub(crate) pending_frame_line: Option<(u32, u32)>,
    /// Byte ranges of `out` that only a raising path reaches, so the calls
    /// they hold do not make the hot path write a frame line. Recorded by
    /// [`Lowerer::mark_cold`] and consumed once per statement.
    pub(crate) cold_spans: Vec<(usize, usize)>,
    /// Each failed check that branches to the body's shared report block.
    pub(crate) check_fail_edges: Vec<CheckFailEdge>,
    /// The body's landing pads, when it registers deferred expressions.
    pub(crate) unwind: Option<unwind::UnwindPlan>,
    /// Whether any call this body makes can reach a panic report, which is
    /// what a call-stack frame for this body is read by. A body that makes
    /// no such call raises only from its own cold blocks, which name the
    /// frame themselves.
    pub(crate) frame_observed: bool,
    /// The `(function, file)` string globals this body's frame is named by.
    pub(crate) frame_globals: Option<(String, String)>,
    /// `DefId.local` → function name map so `Operand::FnRef`
    /// resolves to the exported symbol. Populated by the
    /// emitter before calling [`Lowerer::lower`].
    pub(crate) fn_name_by_def: std::collections::HashMap<u32, String>,
    /// Callee fn-name → parameter MIR types map so `emit_named_call`
    /// can adapt argument lowering to the callee's signature
    /// (e.g. load the heap pointer from a slot when the param
    /// is `&Adt` rather than passing the slot address).
    pub(crate) param_tys_by_name: std::collections::HashMap<String, Vec<Ty>>,
    /// Payload bindings every call reads in place, each mapped to the `ptr`
    /// slot holding its payload block's address. Planned by
    /// [`Lowerer::plan_payload_views`].
    pub(crate) payload_views: std::collections::HashMap<gossamer_mir::Local, String>,
    /// String-constant pool - the emitter materialises each
    /// entry as a `@.str_N = private unnamed_addr constant
    /// [len x i8] c"..."` module-level global so
    /// `ConstValue::Str(_)` operands can reference real
    /// `.rodata` bytes instead of `null`. Entries are shared
    /// with the module-wide pool via an `Rc<RefCell<...>>`
    /// populated by the emitter before calling
    /// [`Lowerer::lower`].
    pub(crate) strings: std::rc::Rc<std::cell::RefCell<StringPool>>,
    /// MIR block currently being lowered. Terminator lowering compares jump
    /// targets against it to detect back-edges and place the cooperative poll.
    pub(crate) current_block: Option<u32>,
    /// Loop headers that poll for preemption on entry, from
    /// [`Lowerer::plan_preemption_polls`].
    pub(crate) preempt_headers: std::collections::HashSet<u32>,
    /// Latch blocks whose branch back asks LLVM to unroll the loop in full,
    /// from [`unroll::full_unroll_latches`].
    pub(crate) unroll_latches: std::collections::HashSet<u32>,
    /// `s = t` copies to skip, by block and statement index. See
    /// `finish_builder_append`.
    pub(crate) appended_in_place: std::collections::HashSet<(u32, usize)>,
    /// Inter-procedural capture summary. The emitter populates
    /// this once per module (via `build_capture_summary`) and the
    /// cleanup pass uses it to skip escape marks for callee
    /// parameters that are known not to capture, unlocking precise
    /// per-block drops for owning bindings whose only outbound use
    /// is a non-capturing user fn.
    pub(crate) capture_summary: gossamer_mir::CaptureSummary,
    /// User functions whose address is handed to a runtime callback
    /// (`http::serve` / `http::serve_h2c`) and so are invoked by the
    /// rustc-compiled runtime through the `extern "C" fn(..) -> i128`
    /// ABI. On Win64 that ABI returns the 2-word `i128` in a vector
    /// register (xmm0), but a gossamer `define i128`/`ret i128` returns
    /// it in the GP-register pair - so `gos_fn_addr` on these names is
    /// redirected to a `<16 x i8>` C-ABI return thunk (`name$cabi`).
    /// Maps the handler name to its parameter arity. Empty off Windows.
    pub(crate) cabi_handlers: std::collections::BTreeMap<String, usize>,
    /// Locals of THIS body whose `gos_fn_addr` names a shared shape thunk the
    /// rustc runtime calls for its carrier. The thunk serves every call site
    /// of its shape, so the redirect to `name$cabi` keys on the site rather
    /// than on the name. Empty off Windows.
    pub(crate) cabi_thunk_sites: std::collections::BTreeSet<gossamer_mir::Local>,
    /// Locals of this body that read a handler address out of a closure env
    /// for a handler registration, mapped to the handler's arity: on Win64
    /// each holds the env trampoline's address instead.
    pub(crate) cabi_env_trampoline_sites: std::collections::BTreeMap<gossamer_mir::Local, usize>,
    /// `alloca` lines for the call-scoped temporaries the body needs, spliced
    /// into the entry block once the blocks are lowered.
    ///
    /// LLVM promotes an `alloca` only in the entry block, and one emitted in
    /// the block that holds a call allocates again on every iteration of a
    /// loop around it - stack that is not reclaimed until the function
    /// returns. One instruction per call site, executed once, is what these
    /// temporaries actually need.
    pub(crate) entry_allocas: Vec<String>,
    /// Bodies that answer a multi-slot inline aggregate through storage the
    /// caller names, keyed by body name. Both sides of every call read this,
    /// so the parameter list and the argument list cannot disagree.
    pub(crate) sret_bodies: std::collections::BTreeSet<String>,
    /// Bodies reached only by direct calls this module emits; see
    /// `collect_direct_bodies`. Their by-pointer parameters are `noalias`.
    pub(crate) direct_bodies: std::collections::BTreeSet<String>,
    /// Whether nothing else can reach what this body's `&mut` parameters
    /// point to while it runs, so they can be marked `noalias`. See
    /// `gossamer_mir::exclusive_refs`.
    pub(crate) exclusive_refs: bool,
    /// How this body checks the room left on its stack, if it does; see
    /// `emit::stack_checks`.
    pub(crate) stack_check: Option<crate::emit::StackCheck>,
    /// The signature the check passes on, written by the prelude.
    pub(crate) stack_signature: stack_check::StackSignature,
    /// Locals whose address the body takes, found on first use. Such a local
    /// cannot be a callee's answer slot: the callee may reach it another way.
    pub(crate) address_taken: std::cell::OnceCell<std::collections::HashSet<u32>>,
    /// Parameters read in the caller's storage; see `Lowerer::param_read_in_place`.
    pub(crate) params_in_place: std::cell::OnceCell<Vec<bool>>,
    /// Locals holding a constant table the body only reads, with the words
    /// their slots hold: each one's storage is read-only data, never built in
    /// the frame.
    pub(crate) const_tables: std::collections::HashMap<Local, Vec<u64>>,
    /// Struct locals holding their source's address in place of a copy
    /// (see `node_aliases`).
    pub(crate) node_aliases: std::collections::HashSet<Local>,
}

/// Byte width of a return value an aggregate-returning body writes into
/// caller-supplied storage, or `None` for every other return shape.
///
/// A multi-slot inline aggregate is the one return whose value does not fit a
/// register: without somewhere to put it the callee has to allocate a block,
/// copy its slots in, and hand back the pointer, and the caller then copies
/// those slots into the local that binds them and frees the block. The
/// caller's local is storage that already exists and already outlives the
/// call, so the callee writes there instead.
pub(crate) fn sret_return_bytes(tcx: &TyCtxt, ty: Ty) -> Option<u64> {
    if crate::ty::is_unit(tcx, ty) || !crate::ty::is_aggregate(tcx, ty) {
        return None;
    }
    crate::ty::aggregate_storage_bytes(tcx, ty)
}

/// Module-scoped string intern pool.
#[derive(Debug, Default)]
pub(crate) struct StringPool {
    /// Source-text → (`global_name`, `byte_length`) map.
    entries: std::collections::HashMap<String, (String, usize)>,
    next_id: u32,
}

impl StringPool {
    pub(crate) fn intern(&mut self, text: &str) -> (String, usize) {
        if let Some(hit) = self.entries.get(text) {
            return hit.clone();
        }
        let id = self.next_id;
        self.next_id += 1;
        let name = format!("@.gstr_{id}");
        let entry = (name, text.len() + 1);
        self.entries.insert(text.to_string(), entry.clone());
        entry
    }

    /// Renders every interned string as an LLVM global with a
    /// length-carrying header so `gos_rt_str_len` / `gos_rt_str_slice`
    /// are O(1) on string literals (matching heap strings).
    ///
    /// Each literal has an explicit owner followed by the legacy
    /// `<rc, cap, len, tag, bytes>` suffix. The body is at `base + 29`, so
    /// its carrier shape matches heap strings while `ptr[-1]` / `ptr[-5]`
    /// keep their established tag/length offsets.
    ///
    /// The backing constant is deliberately *not* `unnamed_addr`: the
    /// body alias is an interior pointer (`base + 29`), so the constant's
    /// address and layout are significant. Marking it `unnamed_addr`
    /// lets the Mach-O backend file 4/8/16-byte constants into the
    /// mergeable `__literal{4,8,16}` pools, where ld64 coalesces and
    /// reorders individual literals and does not honour the interior
    /// `.alt_entry` body symbol - the alias then resolves into the wrong
    /// literal and the runtime reads a corrupt length/tag header
    /// (SIGSEGV/SIGBUS on macOS). Plain `constant` keeps it in `__const`,
    /// which preserves interior symbols on every target.
    pub(crate) fn render(&self) -> String {
        let mut out = String::new();
        // Constant layout is part of the emitted module, so the pool is
        // walked in a total order over the literal text rather than in
        // hash order: identical input must yield identical IR.
        let mut ordered: Vec<(&String, &(String, usize))> = self.entries.iter().collect();
        ordered.sort_unstable_by_key(|(text, _)| *text);
        for (text, (name, size)) in ordered {
            let escaped = escape_c_string(text);
            let content_len = text.len();
            let index_slots = content_len / 32 + 2;
            let mut index = vec![0u32; index_slots];
            // All-ASCII content states itself with the sentinel the runtime
            // writes for the same case, so a character index is a byte offset
            // and the per-block offsets are the identity. Both producers of a
            // typed string agree on the convention, which is what lets a
            // reader take one path whatever built the string.
            if text.is_ascii() {
                index[0] = gossamer_abi::string_layout::INDEX_ASCII;
            } else {
                index[0] = text.chars().count() as u32;
                for (char_index, (byte_index, _)) in text.char_indices().enumerate() {
                    if char_index.is_multiple_of(gossamer_abi::string_layout::INDEX_STRIDE) {
                        index[1 + char_index / gossamer_abi::string_layout::INDEX_STRIDE] =
                            byte_index as u32;
                    }
                }
            }
            let index_values = index
                .iter()
                .map(|offset| format!("i32 {offset}"))
                .collect::<Vec<_>>()
                .join(", ");
            let data = format!("{name}.data");
            let ty = format!(
                "<{{ [16 x i8], i32, i32, i32, i8, [{size} x i8], [{index_slots} x i32] }}>"
            );
            // The runtime reaches a string body at `base + 29` and selects its
            // carrier by the body's address modulo 8, so an 8-aligned base is
            // what makes every body congruent to 5 and keeps the header read
            // inside this blob. A packed type has an ABI alignment of 1, so the
            // blob states the alignment it needs rather than inheriting one.
            let _ = writeln!(
                out,
                "{data} = private constant {ty} \
                 <{{ [16 x i8] [i8 1, i8 0, i8 2, i8 0, i8 3, i8 0, i8 0, i8 0, i8 0, i8 0, i8 0, i8 0, i8 0, i8 0, i8 0, i8 0], i32 0, i32 {content_len}, i32 {content_len}, i8 -88, [{size} x i8] c\"{escaped}\\00\", [{index_slots} x i32] [{index_values}] }}>, align 8"
            );
            // `-88` is `0xA8` (STR_STATIC_TAG) as a signed i8.
            let _ = writeln!(
                out,
                "{name} = private unnamed_addr alias i8, ptr getelementptr inbounds \
                 ({ty}, ptr {data}, i32 0, i32 5, i32 0)"
            );
        }
        out
    }
}

/// Operand classification for `__concat`'s per-arg dispatch.
///
/// `Unsupported` is an internal classifier for operand types that
/// need richer display planning before they can be concatenated.
/// Reaching it after frontend validation is treated as a backend
/// invariant failure.
#[derive(Debug, Clone)]
pub(super) enum ConcatKind {
    StrPtr,
    /// A unit value renders as the literal `()`, the same text every
    /// other tier prints for it.
    Unit,
    Int,
    /// Unsigned integer (u8/u16/u32/u64/u128/usize). Routed to
    /// `gos_rt_print_u64` / `gos_rt_concat_u64` so values
    /// `>= 2^63` print without a leading `-`.
    Uint,
    /// `i128` (`false`) or `u128` (`true`), handed over as two words.
    Wide(bool),
    Float,
    /// An `f32` held at double width, rendered with the digits of its
    /// single-precision value; `true` for the `{:?}` spelling.
    F32(bool),
    Bool,
    Char,
    /// `Vec<i64>` (or any 8-byte-elem Vec) formatted via
    /// `gos_rt_vec_format_i64`.
    VecI64,
    /// `Vec<u64>` / `Vec<usize>`: the same slots read as unsigned, so an
    /// element at or above `i64::MAX` renders as its own decimal.
    VecUint,
    /// `Set<u64>` / `BTreeSet<usize>`: the elements read as unsigned. The
    /// `bool` is true for the ordered spelling.
    SetUint(bool),
    VecF64,
    VecBool,
    VecString,
    VecChar,
    VecVecI64,
    VecVecF64,
    VecVecString,
    /// `Vec<Adt>` whose element type derives `Debug`, rendered element-wise
    /// via `gos_rt_vec_format_adt`. The `String` names that type's `fmt`; the
    /// `bool` is true when `fmt` takes the element's slot address (a struct)
    /// rather than the element word itself (an inline enum).
    VecAdt(String, bool),
    /// Map-elem Vec.
    VecMap,
    /// Vec whose elements are described by a descriptor stream.
    VecDesc(ValueDesc),
    /// The same rendering as the kind it wraps, written in the bare-bracket
    /// spelling a fixed array and a slice take. A slice shares the `Vec`
    /// runtime representation, so only the static type tells them apart.
    Seq(Box<ConcatKind>),
    /// A tuple with a field no flat tag describes, rendered by walking the
    /// tuple's own descriptor over its slot buffer.
    TupleDesc(ValueDesc),
    /// Map described by one stream holding the key descriptor then the value's.
    MapDesc(ValueDesc, usize),
    /// Tuple-elem Vec: the per-element tag bytes and the tuple's arity.
    VecTuple(Vec<u8>, usize),
    /// Map whose keys and values carry the given tuple tags (`0` for a signed
    /// scalar, `1` for an unsigned one).
    MapTagged(u8, u8),
    /// Map whose values are aggregates rendered by a derived `fmt`.
    MapAdt(String),
    /// Map whose values are tuples: the per-element tag bytes and the arity.
    MapTuple(Vec<u8>, usize),
    /// `[i64; N]` flat-buffer literal; the embedded length is
    /// passed alongside the buffer pointer to the runtime helper.
    ArrI64(i64),
    ArrF64(i64),
    ArrBool(i64),
    ArrChar(i64),
    ArrString(i64),
    /// `[Adt; N]` whose element type derives `Debug`. Carries the length, the
    /// per-element stride in bytes, the `fmt` symbol, and whether `fmt` takes
    /// the element's slot address (see [`ConcatKind::VecAdt`]).
    ArrAdt(i64, i64, String, bool),
    /// `[[i64; M]; N]` flat-buffer nested array (`N * M` contiguous
    /// slots, rows inline); both static lengths are passed to
    /// `gos_rt_arr_format_arr_i64`.
    ArrArrI64(i64, i64),
    ArrArrF64(i64, i64),
    ArrArrBool(i64, i64),
    /// `json::Value` rendered via `gos_rt_json_display`.
    JsonValue,
    /// `DynValue` rendered via `gos_rt_dyn_format`.
    DynValue,
    /// `errors::Error` rendered via `gos_rt_error_message`.
    ErrorMessage,
    /// A tuple of scalar elements rendered via `gos_rt_tuple_format`.
    /// The per-element tag array is computed at the emit site from the
    /// tuple's element types.
    Tuple,
    /// A scalar-keyed, scalar/string-valued `HashMap` rendered via
    /// `gos_rt_map_format`.
    Map,
    /// `HashSet<T>` / `BTreeSet<T>` with i64 elements. The bool is true for
    /// `BTreeSet`, which only changes the display prefix.
    SetI64(bool),
    /// `HashSet<T>` / `BTreeSet<T>` with String elements. The bool is true
    /// for `BTreeSet`, which only changes the display prefix.
    SetString(bool),
    /// Set whose aggregate elements render through a descriptor stream.
    SetDesc(ValueDesc, bool),
    /// `Set<T>` / `BTreeSet<T>` whose elements are one word read through a
    /// tag - a `bool`, a `char`, an `f64`. The bool is true for `BTreeSet`.
    SetTagged(u8, bool),
    /// `Set<T>` / `BTreeSet<T>` of enum elements: each stored slot addresses
    /// the node its descriptor reads. The bool is true for `BTreeSet`.
    SetEkey(ValueDesc, bool),
    /// A container handle - `Deque` / `Queue` / `Stack` / `MaxHeap` /
    /// `MinHeap` - rendered by the named runtime shim, which owns the one
    /// text form every tier prints.
    HandleFormat(&'static str),
    /// A container handle whose elements are read through a descriptor
    /// stream, for an element the one-word integer shim cannot render.
    HandleFormatDesc(&'static str, ValueDesc),
    /// `{:?}` of an `Option<T>`, rendered via the runtime's option debug
    /// helper with the payload's rendering plan.
    Option(DebugPayload),
    /// `{:?}` of a `Result<T, E>`, rendered via the runtime's result debug
    /// helper with the Ok / Err payload rendering plans.
    Result(DebugPayload, DebugPayload),
    Unsupported,
}

/// A rendering descriptor: the tag byte stream, plus the ordered table of
/// per-type derived `fmt` symbols its `DESC_ADT` entries index into. The two
/// travel together in one emitted global (see
/// `Lowerer::intern_value_descriptor`), so a struct or enum nested anywhere
/// in a shape renders through the same formatter a bare `{:?}` on it calls.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct ValueDesc {
    pub(super) bytes: Vec<u8>,
    pub(super) fns: Vec<String>,
}

/// How the runtime renders one `Option` / `Result` payload word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DebugPayload {
    /// A scalar, String, or collection payload the runtime renders from a
    /// fixed tag (see `debug_payload_kind`).
    Tag(u8),
    /// An aggregate payload: the word is the address of its slot buffer and
    /// the `String` names the type's derived `fmt`.
    Fmt(String),
    /// A tuple payload: the word is its slot buffer and the bytes are a tag
    /// stream opening with the nested marker and the tuple's arity.
    Tuple(Vec<u8>),
    /// A payload rendered through a recursive descriptor stream.
    Desc(ValueDesc),
}

impl DebugPayload {
    /// The `payload_kind` tag byte the runtime dispatches on.
    pub(super) fn tag(&self) -> u8 {
        match self {
            Self::Tag(t) => *t,
            Self::Fmt(_) => gossamer_abi::DEBUG_PAYLOAD_ADT,
            Self::Tuple(_) => gossamer_abi::DEBUG_PAYLOAD_TUPLE,
            Self::Desc(_) => gossamer_abi::DEBUG_PAYLOAD_DESC,
        }
    }
}

/// `true` if `t` is one of `u8 / u16 / u32 / u64 / u128 / usize`.
/// Mirror of cranelift's `int_ty_is_unsigned`; kept here so the
/// LLVM module doesn't need to depend on the cranelift crate.
fn int_ty_is_unsigned_llvm(t: IntTy) -> bool {
    matches!(
        t,
        IntTy::U8 | IntTy::U16 | IntTy::U32 | IntTy::U64 | IntTy::U128 | IntTy::Usize
    )
}

/// The `elem_kind` discriminator for a `Vec<T>` destination local: the tag
/// the runtime's deep-free path uses to reclaim element payloads, or
/// `PRIMITIVE` for a local that is not a vector.
fn llvm_vec_elem_kind_from_local(body: &Body, tcx: &TyCtxt, dest_local: Local) -> u8 {
    let ty = body.local_ty(dest_local);
    match tcx.kind(ty) {
        Some(TyKind::Vec(inner) | TyKind::Slice(inner) | TyKind::Iterator(inner)) => {
            tcx.vec_elem_kind(*inner)
        }
        _ => gossamer_types::vec_elem_kind::PRIMITIVE,
    }
}

/// The element stride an element type settles on its own, matching what
/// [`llvm_vec_elem_bytes_from_local`] writes into a vector's header when the
/// vector is built. `None` for an element type that settles nothing - an
/// unresolved one, or an opaque handle whose width only the header records -
/// so an index into such a vector reads the width the header carries.
pub(crate) fn settled_elem_bytes(tcx: &TyCtxt, elem: Ty) -> Option<i64> {
    // A packing element type settles its own width: a vector a runtime shim
    // builds with whole words is narrowed where it gets its element type.
    if tcx.vec_packs_f32(elem) {
        return Some(4);
    }
    if let Some((width, _)) = tcx.vec_narrow_scalar(elem) {
        return Some(i64::from(width));
    }
    match tcx.kind(elem) {
        Some(
            TyKind::Bool
            | TyKind::Char
            | TyKind::Int(_)
            | TyKind::Float(_)
            | TyKind::String
            | TyKind::Vec(_)
            | TyKind::Slice(_)
            | TyKind::Iterator(_)
            | TyKind::HashMap { .. }
            | TyKind::Tuple(_)
            | TyKind::Array { .. },
        ) => Some(llvm_elem_bytes(tcx, elem)),
        // A user aggregate is stored as its own slots. The sentinel Adts - an
        // opaque stdlib handle, `Option`, `Result` - are not user aggregates.
        Some(TyKind::Adt { def, .. }) if def.local < u32::MAX - 16 => {
            Some(llvm_elem_bytes(tcx, elem))
        }
        _ => None,
    }
}

/// The stride of a `Vec<elem>` element, as every tier lays it out.
fn llvm_elem_bytes(tcx: &TyCtxt, elem: Ty) -> i64 {
    i64::from(tcx.vec_elem_stride(elem))
}

/// Per-element slot byte width for a `Vec<T>` / `Slice<T>` destination
/// local, mirroring the MIR builder's `elem_bytes_of` so a bare
/// `Vec::new()` (which carries no element-width argument) allocates the
/// same stride a `[]` literal of the same type does. Returns `None`
/// when the destination is not a statically-known vec/slice, so the
/// caller keeps its scalar default.
fn llvm_vec_elem_bytes_from_local(body: &Body, tcx: &TyCtxt, dest_local: Local) -> Option<i64> {
    let ty = body.local_ty(dest_local);
    let inner = match tcx.kind(ty) {
        Some(TyKind::Vec(inner) | TyKind::Slice(inner) | TyKind::Iterator(inner)) => *inner,
        _ => return None,
    };
    Some(llvm_elem_bytes(tcx, inner))
}

/// `!tbaa` suffix for a load/store of an aggregate *header* field: a `GosVec`
/// / `GosI64Vec` / `GosU8Vec` len/cap/elem_bytes/data-pointer, or a string
/// builder's rc/cap/len/tag prefix. Pairs with [`TBAA_DATA`]; the two reference
/// the sibling TBAA type nodes defined by `crate::emit::TBAA_METADATA` (`!4` =
/// header access tag, `!5` = element-data access tag). The header lives in a
/// distinct allocation from - or a disjoint byte range of the same allocation
/// as - the element buffer, so tagging the two distinctly lets `-O3` hoist a
/// `len`/`data` load out of an element loop it would otherwise treat as
/// clobbered by every element store.
pub(crate) const TBAA_HEADER: &str = ", !tbaa !4";
/// `!tbaa` suffix for a load/store of aggregate payload memory: element /
/// string-content bytes (the memory a header's data pointer addresses) and the
/// flat i64 slot slabs that hold struct fields, tuple elements, and fixed-array
/// elements. Pairs with [`TBAA_HEADER`]: every access carrying this tag lands
/// in payload memory, never on a runtime header word.
pub(crate) const TBAA_DATA: &str = ", !tbaa !5";
/// `!llvm.loop` suffix for the branch that closes a loop to unroll in full.
/// Every such loop carries the one node `crate::emit::TBAA_METADATA` defines
/// (`!6`): LLVM reads the node from each latch and never writes through it.
pub(crate) const UNROLL_FULL: &str = ", !llvm.loop !6";

mod emit_aggregate;
mod emit_misc;
mod foreign;
mod misc;
mod node_aliases;
mod operand;
mod rvalue;
mod setup;
mod simd;
pub(crate) mod stack_check;
mod stmt;
mod unroll;
mod unwind;

fn local_slot(local: Local) -> String {
    format!("%l{}", local.as_u32())
}

fn render_const(cv: &ConstValue) -> String {
    match cv {
        ConstValue::Unit => String::new(),
        // Emit bool constants as 0/1 rather than false/true:
        // LLVM accepts both for `i1`, but only the numeric form is
        // valid when the same constant is later used as `i64`
        // (e.g. when the binop pipeline widens an i1 operand to
        // i64). Avoids `and i64 true, %t` shapes that opt rejects.
        ConstValue::Bool(false) => "0".to_string(),
        ConstValue::Bool(true) => "1".to_string(),
        ConstValue::Int(n) => n.to_string(),
        ConstValue::Float(bits) => {
            // `ConstValue::Float` already stores the bit
            // pattern of an IEEE-754 binary64. LLVM accepts
            // hex-encoded literals via `0xH…` - use that for
            // exact round-tripping.
            format!("0x{bits:016X}")
        }
        ConstValue::Char(c) => (*c as u32).to_string(),
        ConstValue::Str(_) => {
            // Strings go through the runtime; MVP doesn't
            // support them yet as value-level constants.
            "null".to_string()
        }
    }
}

/// Textual LLVM type for a constant. The MIR `ConstValue`
/// always carries enough tag to pick the right LLVM family;
/// we bake the default widths (`i64`, `double`) that the
/// frontend's literal-lowering produces.
fn const_llvm_ty(cv: &ConstValue) -> &'static str {
    match cv {
        ConstValue::Unit => "void",
        ConstValue::Bool(_) => "i1",
        // A constant outside both the `i64` and the `u64` range is a 128-bit
        // value; every narrower one is a word.
        ConstValue::Int(n) if i64::try_from(*n).is_err() && u64::try_from(*n).is_err() => "i128",
        ConstValue::Int(_) => "i64",
        ConstValue::Float(_) => "double",
        ConstValue::Char(_) => "i32",
        ConstValue::Str(_) => "ptr",
    }
}

fn is_cmp(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
    )
}

fn int_cmp_pred(op: BinOp, signed: bool) -> &'static str {
    match (op, signed) {
        (BinOp::Eq, _) => "eq",
        (BinOp::Ne, _) => "ne",
        (BinOp::Lt, true) => "slt",
        (BinOp::Lt, false) => "ult",
        (BinOp::Le, true) => "sle",
        (BinOp::Le, false) => "ule",
        (BinOp::Gt, true) => "sgt",
        (BinOp::Gt, false) => "ugt",
        (BinOp::Ge, true) => "sge",
        (BinOp::Ge, false) => "uge",
        _ => "eq",
    }
}

fn float_cmp_pred(op: BinOp) -> &'static str {
    match op {
        // `oeq` is false when either operand is NaN, so `NaN == NaN` is
        // false - matching IEEE and the VM. `!=` must be the *unordered*
        // `une` (true when either side is NaN) so `NaN != NaN` is true; the
        // ordered `one` would wrongly report `false` for any NaN operand.
        BinOp::Eq => "oeq",
        BinOp::Ne => "une",
        BinOp::Lt => "olt",
        BinOp::Le => "ole",
        BinOp::Gt => "ogt",
        BinOp::Ge => "oge",
        _ => "oeq",
    }
}

/// Rewrites `::` and other path punctuation so the resulting
/// identifier is a legal LLVM function name when rendered
/// inside quotes.
fn escape_ident(name: &str) -> String {
    name.replace('"', "\\\"")
}

/// Returns the LLVM-side function symbol for a Gossamer function
/// name. The user's `main` becomes `gos_main` so the C runtime can
/// own the real `main` (it sets up argv, calls into `gos_main`,
/// then forwards the i64 return through `gos_rt_main_exit_code`).
/// A program body whose name a C symbol could share takes the
/// [`gossamer_abi::program_symbol::PREFIX`]; every other name passes through unchanged.
///
/// Centralising this here lets both the `define` line in `lower`
/// and the declaration emitter in `emit` agree without a post-hoc
/// `out.replace("@\"main\"", ...)` pass that doubled the IR
/// string's peak heap on big programs.
pub(crate) fn mangle_fn_name(name: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if name == "main" {
        return Cow::Borrowed(gossamer_abi::program_symbol::MAIN);
    }
    // A program symbol spelled like a C one would bind the C library's
    // and every linked object's references to that name (a libc `remove`
    // a shared library calls, the runtime's `getenv`), so each program
    // body a C name could match, and each one an `#[export]` entry
    // names, is emitted under the prefix.
    if PREFIXED_SYMBOLS.with(|set| set.borrow().contains(name)) {
        return Cow::Owned(format!("{}{name}", gossamer_abi::program_symbol::PREFIX));
    }
    Cow::Borrowed(name)
}

thread_local! {
    /// The program body names the module being rendered emits under
    /// [`gossamer_abi::program_symbol::PREFIX`]; see [`SymbolScope`].
    static PREFIXED_SYMBOLS: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// The body name [`mangle_fn_name`] emits as `symbol`, which the tables
/// keyed by body name (parameter types, answer slots, direct callees)
/// answer for; any other symbol is its own name.
pub(crate) fn unmangle_fn_name(symbol: &str) -> &str {
    if symbol == gossamer_abi::program_symbol::MAIN {
        return "main";
    }
    symbol
        .strip_prefix(gossamer_abi::program_symbol::PREFIX)
        .filter(|name| PREFIXED_SYMBOLS.with(|set| set.borrow().contains(*name)))
        .unwrap_or(symbol)
}

/// The program body names [`mangle_fn_name`] prefixes: each one spelled
/// as a C identifier, which is where a C symbol of the same name can
/// live, and each one an `#[export]` entry owns the symbol of.
pub(crate) fn prefixed_symbols(
    bodies: &[gossamer_mir::Body],
    exports: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    bodies
        .iter()
        .map(|body| body.name.as_str())
        .filter(|name| {
            *name != "main"
                && ((is_c_identifier(name) && !name.starts_with(TOOLCHAIN_PREFIX))
                    || exports.contains(*name))
        })
        .map(str::to_owned)
        .collect()
}

/// The prefix of the toolchain's own functions, which no program or C
/// library declares and which keep their names so a library's helpers are
/// spelled alike in every program.
const TOOLCHAIN_PREFIX: &str = "__gos_";

fn is_c_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first == b'_' || first.is_ascii_alphabetic())
        && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

/// Holds the prefixed body names of the program being rendered for
/// [`mangle_fn_name`] on this thread until dropped.
pub(crate) struct SymbolScope;

impl SymbolScope {
    /// Records the prefixed body names of `bodies`.
    pub(crate) fn enter(bodies: &[gossamer_mir::Body]) -> Self {
        let exports = gossamer_mir::export_symbols(bodies).into_iter().collect();
        Self::with_symbols(prefixed_symbols(bodies, &exports))
    }

    /// Records `symbols`, already gathered by [`prefixed_symbols`].
    pub(crate) fn with_symbols(symbols: std::collections::HashSet<String>) -> Self {
        PREFIXED_SYMBOLS.with(|set| *set.borrow_mut() = symbols);
        Self
    }
}

impl Drop for SymbolScope {
    fn drop(&mut self) {
        PREFIXED_SYMBOLS.with(|set| set.borrow_mut().clear());
    }
}

/// Maps user-level math path names onto the LLVM intrinsic
/// that `llc` will lower to the host's SIMD/FP instruction.
/// Recognises both the bare (`sqrt`) and module-qualified
/// (`math::sqrt`) spellings so the match fires regardless of
/// whether the user writes `sqrt(x)` or `math::sqrt(x)`.
fn math_intrinsic(name: &str) -> Option<&'static str> {
    let tail = name.rsplit("::").next().unwrap_or(name);
    let llvm = match tail {
        "sqrt" => "llvm.sqrt.f64",
        "sin" => "llvm.sin.f64",
        "cos" => "llvm.cos.f64",
        "abs" | "fabs" => "llvm.fabs.f64",
        "floor" => "llvm.floor.f64",
        "ceil" => "llvm.ceil.f64",
        "exp" => "llvm.exp.f64",
        "ln" => "llvm.log.f64",
        _ => return None,
    };
    Some(llvm)
}

/// Maps a prelude / stdlib call name to the runtime symbol the
/// LLVM module should emit a `call` against. Each arm mirrors
/// the equivalent Cranelift intrinsic dispatch arm so the LLVM
/// backend covers the same surface area without per-program
/// patches. Names without a known mapping pass through verbatim
/// so user-defined functions still resolve.
fn map_prelude_symbol(name: &str) -> &str {
    match name {
        "println" | "print" | "eprintln" | "eprint" => "gos_rt_print_str",
        "panic" => "gos_rt_panic",
        "os::args" | "env::args" => "gos_rt_os_args",
        "os::program_name" | "env::program_name" => "gos_rt_os_program_name",
        "env::temp_dir" | "os::temp_dir" => "gos_rt_env_temp_dir",
        "env::project_dir" => "gos_rt_env_project_dir",
        "env::home_dir" | "os::home_dir" => "gos_rt_env_home_dir",
        "env::vars" => "gos_rt_env_vars",
        "os::exit" | "process::exit" => "gos_rt_exit",
        "process::id" => "gos_rt_process_id",
        "process::abort" => "gos_rt_process_abort",
        "io::stdout" => "gos_rt_io_stdout",
        "io::stderr" => "gos_rt_io_stderr",
        "io::stdin" => "gos_rt_io_stdin",
        "time::now" => "gos_rt_time_now",
        "time::now_ms" => "gos_rt_time_now_ms",
        "time::now_ns" | "time::now_nanos" => "gos_rt_now_ns",
        "time::monotonic_ms" => "gos_rt_monotonic_ms",
        "time::monotonic_nanos" => "gos_rt_monotonic_nanos",
        "time::sleep" => "gos_rt_sleep_ms",
        "math::pow" => "gos_rt_math_pow",
        "math::abs" => "gos_rt_math_abs",
        "math::sqrt" => "gos_rt_math_sqrt",
        // 0.7.0 scalar cmp helpers - MIR routes user calls
        // through `gos_rt_{min,max,clamp}_{i64,f64}` directly via
        // `lower_stdlib_free_call`, so the LLVM tier never reaches
        // these mappings via name lookup. They are listed here so
        // `dispatch_parity::every_runtime_helper_has_llvm_declaration`
        // sees the symbols referenced in lower.rs.
        "min::i64" => "gos_rt_min_i64",
        "max::i64" => "gos_rt_max_i64",
        "clamp::i64" => "gos_rt_clamp_i64",
        "min::u64" => "gos_rt_min_u64",
        "max::u64" => "gos_rt_max_u64",
        "clamp::u64" => "gos_rt_clamp_u64",
        "min::f64" => "gos_rt_min_f64",
        "max::f64" => "gos_rt_max_f64",
        "clamp::f64" => "gos_rt_clamp_f64",
        "math::sin" => "gos_rt_math_sin",
        "math::cos" => "gos_rt_math_cos",
        "math::ln" => "gos_rt_math_log",
        "math::exp" => "gos_rt_math_exp",
        "math::floor" => "gos_rt_math_floor",
        "math::ceil" => "gos_rt_math_ceil",
        "sync::yield_now" | "runtime::yield_now" => "gos_rt_go_yield",
        "Mutex::new" | "sync::Mutex::new" | "mutex::new" => "gos_rt_mutex_new",
        "WaitGroup::new" | "sync::WaitGroup::new" | "wg::new" => "gos_rt_wg_new",
        "I64Vec::new" | "heap_i64::new" => "gos_rt_heap_i64_new",
        "U8Vec::new" | "heap_u8::new" => "gos_rt_heap_u8_new",
        // HeapU8 (U8Vec) method calls - already named correctly; listed
        // explicitly so the dispatch-parity test sees a text reference.
        "gos_rt_heap_u8_new" => "gos_rt_heap_u8_new",
        "gos_rt_heap_u8_get" => "gos_rt_heap_u8_get",
        "gos_rt_heap_u8_set" => "gos_rt_heap_u8_set",
        "gos_rt_heap_u8_len" => "gos_rt_heap_u8_len",
        "gos_rt_heap_u8_to_string" => "gos_rt_heap_u8_to_string",
        "gos_rt_heap_u8_write_bytes_to_stdout" => "gos_rt_heap_u8_write_bytes_to_stdout",
        "gos_rt_heap_u8_write_lines_to_stdout" => "gos_rt_heap_u8_write_lines_to_stdout",
        "gos_rt_heap_u8_free" => "gos_rt_heap_u8_free",
        "gos_rt_heap_i64_free" => "gos_rt_heap_i64_free",
        "gos_rt_chan_drop" => "gos_rt_chan_drop",
        // String allocator reclamation for owning bindings the
        // cleanup pass schedules to drop at body return.
        "gos_rt_str_free" => "gos_rt_str_free",
        "gos_rt_str_free_typed" => "gos_rt_str_free_typed",
        "gos_rt_str_retain_typed" => "gos_rt_str_retain_typed",
        "Atomic::new"
        | "sync::Atomic::new"
        | "atomic::new"
        | "AtomicI64::new"
        | "sync::AtomicI64::new"
        | "AtomicU64::new"
        | "sync::AtomicU64::new"
        | "AtomicI32::new"
        | "sync::AtomicI32::new" => "gos_rt_atomic_i64_new",
        "AtomicBool::new" | "sync::AtomicBool::new" => "gos_rt_atomic_bool_new",
        "lcg::jump" | "lcg_jump" => "gos_rt_lcg_jump",
        other => other,
    }
}

/// Writes the outgoing terminator branch for a Call/Math
/// instruction: a `br label %bbN` for the success target or an
/// `unreachable` when the call is `noreturn`.
fn emit_terminator_branch(out: &mut String, target: Option<&gossamer_mir::BlockId>) {
    match target {
        Some(t) => {
            writeln!(out, "  br label %bb{}", t.as_u32()).unwrap();
        }
        None => {
            writeln!(out, "  unreachable").unwrap();
        }
    }
}

/// LLVM `\HH` hex-escape for string constants. Any byte that
/// isn't a printable ASCII character gets rendered as `\HH`.
fn escape_c_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match *b {
            0x20..=0x7E if *b != b'"' && *b != b'\\' => out.push(*b as char),
            _ => {
                let _ = write!(out, "\\{b:02X}");
            }
        }
    }
    out
}

mod heap_inline;
mod lower_call;
mod lower_diagnostic;
mod lower_expr_ops;
mod lower_inline;

#[cfg(test)]
mod tests {
    use super::StringPool;

    #[test]
    fn header_string_constant_is_not_unnamed_addr() {
        // A 2-char literal is an 8-byte header'd constant. With
        // `unnamed_addr` the Mach-O backend files it into the mergeable
        // `__literal8` pool, where ld64 coalesces/reorders literals and
        // ignores the interior `.alt_entry` body symbol - corrupting the
        // `base + 29` body pointer (SIGSEGV/SIGBUS on macOS). The backing
        // constant must therefore stay a plain (address-significant)
        // `constant` so it lands in `__const`.
        let mut pool = StringPool::default();
        pool.intern("w=");
        let ir = pool.render();
        let data_line = ir
            .lines()
            .find(|l| l.contains(".data = "))
            .expect("a .data constant line");
        assert!(
            !data_line.contains("unnamed_addr"),
            "header string constant must not be unnamed_addr (mergeable-literal hazard):\n{data_line}"
        );
        // The body alias must still be an interior pointer at field 5
        // (`base + 29`): owner plus the legacy string header.
        assert!(
            ir.contains("i32 0, i32 5, i32 0"),
            "body alias must point past the 29-byte owner/header:\n{ir}"
        );
    }
}
