//! In-process Cranelift JIT used by `gos --vm`.
//!
//! Reuses the [`super::native::lower_program_serial`] HIR → MIR → CLIF
//! pipeline that the AOT object backend drives, swapping the
//! `ObjectModule` for a `JITModule`. The resulting raw fn pointers
//! are returned in a [`JitArtifact`] that the bytecode VM reads at
//! every `Op::Call` so hot user functions execute as native code
//! instead of dispatching through the bytecode loop.
//!
//! The VM's register-based dispatch maps cleanly onto SSA, so the
//! same MIR form the AOT path consumes drops straight in. Functions
//! whose codegen path can't lower a feature (closures, dynamic
//! shapes, …) are simply skipped; the VM's existing bytecode
//! interpreter still handles them.

#![allow(unsafe_code)]

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use cranelift_jit::{JITBuilder, JITModule};
use gossamer_abi::jit_carrier::{CarrierBoxMetas, CarrierNode, CarrierShape};
use gossamer_mir::Body;
use gossamer_types::{ArrayLen, Ty, TyCtxt, TyKind};

use crate::jit_memory::NativeCodeHeap;
use crate::native::{FailedBody, build_native_isa, lower_program_serial};
pub use gossamer_abi::static_storage::{StaticClass, StaticStorage};

/// Encoding of one slot in a fixed-array parameter's flat block. Every
/// class occupies a full 8-byte slot; they differ in how the trampoline
/// writes a VM value into it and reads one back out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArrayElem {
    /// A signed 64-bit integer, written as itself.
    I64,
    /// An IEEE-754 double, written as its bit pattern.
    F64,
    /// A Unicode scalar, written as its `u32` code point.
    Char,
}

/// The element of a `Vec` narrower than a word that crosses the JIT boundary
/// at its own width, as compiled code stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NarrowElem {
    /// `i8`.
    I8,
    /// `i16`.
    I16,
    /// `u16`.
    U16,
    /// `i32`.
    I32,
    /// `u32`.
    U32,
    /// `bool`, one byte.
    Bool,
    /// `char`, its four-byte code point.
    Char,
    /// `f32`, its four-byte IEEE value.
    F32,
}

impl NarrowElem {
    /// The bytes one element takes.
    #[must_use]
    pub const fn bytes(self) -> u32 {
        match self {
            Self::I8 | Self::Bool => 1,
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::Char | Self::F32 => 4,
        }
    }

    /// Whether the element widens by sign extension.
    #[must_use]
    pub const fn signed(self) -> bool {
        matches!(self, Self::I8 | Self::I16 | Self::I32)
    }
}

/// Cranelift register class for one parameter or return slot of a
/// JIT-compiled body. Used by the dispatch trampoline to pick the
/// right marshalling shape per slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitKind {
    /// A 64-bit signed integer (`i64`, `i32` widened, `usize`, …).
    I64,
    /// A 64-bit IEEE-754 float.
    F64,
    /// A 1-bit boolean represented as `i8` in the cranelift ABI.
    Bool,
    /// A Unicode scalar (`char`) crossing the boundary as its `u32` code
    /// point in an integer register. The trampoline reads a `Value::Char`
    /// for a parameter and re-wraps a returned word through `char::from_u32`.
    Char,
    /// A shared reference to a scalar (`&self` on a primitive): the body
    /// reads the value through the address, so the trampoline passes a
    /// slot holding it.
    ScalarRef,
    /// The unit value (no representation; the body has no return).
    Unit,
    /// A runtime [`gossamer_runtime::GossamerValue`] - the u64-packed shape the
    /// codegen uses for any non-scalar type (String, Tuple, Array,
    /// Struct, Variant, Closure, Channel). Aggregate values cross
    /// the JIT boundary as `gossamer_runtime::GossamerValue`
    /// handles; the trampoline marshals via
    /// `Value::to_raw` / `Value::from_raw`.
    Value,
    /// A heap enum crossing the boundary as its NATIVE tagged pointer
    /// (the compiled-tier representation the JIT body works with
    /// directly, zero conversion). The payload is the VM-side
    /// shape-table index used to re-wrap returned pointers. Integer
    /// register class.
    EnumPtr(u32),
    /// A `Result<E, errors::Error>` RETURN whose `Ok` payload is a heap enum
    /// of the carried shape-table index. The body returns the by-value
    /// two-word `i128` `[disc, payload]` (the `gos_rt_result_new` shape): on
    /// `Ok` the payload is the native enum pointer, on `Err` a native
    /// `*mut GosError`. The trampoline decodes the `i128` and marshals each
    /// side back to a VM `Value`. Return-only.
    ResultEnumPtr(u32),
    /// An `Option` / `Result` crossing the boundary as its two words
    /// `[disc, payload]` through the body's carrier entry thunk, which reads a
    /// parameter's words from memory and writes an answered carrier through an
    /// out-pointer. The shape names what each arm's payload word holds, down
    /// through nested carriers kept in counted boxes. A parameter is lent to
    /// the body; an answer is owned by the caller. Integer register class.
    Carrier(CarrierShape),
    /// An `i128` / `u128` (`unsigned`) crossing the boundary as its two
    /// words, low then high, through the body's carrier entry thunk: a
    /// parameter as the address of the words, an answer through the
    /// out-pointer. Integer register class.
    Wide {
        /// Whether the value is a `u128`.
        unsigned: bool,
    },
    /// An all-scalar user struct (`&self` / `&mut self` / by-value)
    /// crossing the boundary as a pointer to a flat field-slot block
    /// (one 8-byte slot per field, field `i` at byte offset `i * 8`, NO
    /// RC header - the compiled tier's struct layout). The payload is
    /// the VM-side struct-shape-table index. The trampoline builds a
    /// fresh block from the VM `Value::Struct`, passes its pointer, and
    /// for a `&mut` parameter writes the mutated block back into the
    /// caller's binding. A by-value return uses the native structural-return
    /// ABI: the trampoline supplies a caller-owned block as a hidden trailing
    /// argument and reads that block after the body returns. Integer register
    /// class.
    StructPtr(u32),
    /// A fixed array of a scalar element (`[i64; N]`, `[f64; N]`,
    /// `[bool; N]`, `[char; N]`) crossing the boundary as a pointer to a
    /// flat block of `N` 8-byte slots - element `i` at byte offset
    /// `i * 8`, no header, the layout the compiled tier indexes with a
    /// static stride. The payloads are the element count, which is part of
    /// the type so the block needs no length word, and the element's class,
    /// which says how each slot is encoded. The trampoline builds a fresh
    /// block from the VM array, passes its pointer, and reclaims the block
    /// once the body returns. Parameter-only. Integer register class.
    ArrayBlockPtr(u32, ArrayElem),
    /// A `String` crossing the boundary as the runtime's native
    /// `*mut c_char` cstring pointer (the flat-ABI shape the codegen
    /// uses). The trampoline builds a fresh owned cstring from the VM
    /// String for a param, and reads back + frees a returned cstring.
    /// Integer register class.
    NativeStr,
    /// A `Vec<i64>` crossing the boundary as the runtime's native
    /// `*mut GosVec` pointer (8-byte primitive slots). The trampoline
    /// builds a fresh owned `GosVec` from the VM vec for a param, and
    /// reads back + frees a returned `GosVec`. Integer register class.
    NativeVecI64,
    /// A `Vec<String>` / `[String]` crossing as the runtime's `*mut GosVec`
    /// tagged as string-element storage, each slot an owned cstring. The
    /// trampoline builds one from the VM sequence and frees it after the
    /// call; a returned one is read back and freed the same way.
    NativeVecStr,
    /// A `Vec<f64>` crossing as a native `*mut GosVec` (8-byte float
    /// slots). Same marshalling as [`Self::NativeVecI64`], f64 elements.
    NativeVecF64,
    /// A `Vec<(i64, f64)>` crossing as a native `*mut GosVec` with
    /// 16-byte primitive slots (`[i64 @ +0][f64 @ +8]`, the compiled-tier
    /// tuple layout). The trampoline builds the vector from the VM tuples
    /// and frees it after the call. Integer register class.
    NativeVecTupleIF,
    /// A `Vec` of a struct of scalars crossing as a native `*mut GosVec`
    /// whose elements are the struct's slots inline; the index is the
    /// struct's shape. Integer register class.
    NativeVecStruct(u32),
    /// A `Vec<u8>` crossing as a native `*mut GosVec` with one-byte
    /// primitive slots, the packed layout the compiled tiers index. The
    /// trampoline builds it from the VM's byte storage and reads the bytes
    /// back. Integer register class.
    NativeVecU8,
    /// A `Vec` of a [`NarrowElem`] crossing as a native `*mut GosVec` of
    /// elements at their own width, built and read back as
    /// [`Self::NativeVecU8`] is. Integer register class.
    NativeVecNarrow(NarrowElem),
    /// A `&mut [u8]` crossing as a `*mut GosVec` header that lends the
    /// caller's bytes for the call: the body reads and writes them in place,
    /// so nothing is copied in or back, which a slice that cannot change
    /// length allows. Integer register class.
    BytesView,
    /// A `Vec<Vec<i64>>` (`[[i64]]`) crossing as a native outer `*mut GosVec`
    /// tagged `vec_elem_kind::VEC` (8-byte pointer slots), each slot a pointer
    /// to an inner `*mut GosVec` of i64 - the AOT-tier `[[i64]]` layout the
    /// JIT body reads directly when it indexes `graph[node]` and iterates the
    /// inner vec. The trampoline marshals through an Arc-identity cache (a
    /// graph reused across calls is built once) and frees the nested structure
    /// at Vm teardown rather than per call. Param only. Integer register class.
    NativeVecVecI64,
    /// A `U8Vec` opaque byte buffer crossing as the runtime's native
    /// `*mut GosU8Vec` pointer. The bytecode VM backs `U8Vec` with a
    /// registry handle, so the trampoline copies the bytes into a fresh
    /// native buffer for the call and copies the (mutated) bytes back
    /// afterwards. Integer register class.
    U8VecHandle,
    /// A `sync::Mutex` parameter: the runtime lock the VM value holds a share
    /// of, lent for the call. Integer register class.
    MutexHandle,
    /// A `Frozen<T>`: the counted node its record lies in, which the body
    /// reads where it lies. `shape` is the record's struct shape; `wrapped`
    /// says the record is a one-element tuple of a value that is not a struct
    /// or a tuple. The VM's box keeps a native copy of the record, built once.
    FrozenBox {
        /// The record's struct-shape index.
        shape: u32,
        /// Whether the record wraps the value in a one-element tuple.
        wrapped: bool,
    },
    /// A value of an `impl Drop` type: the address of its one word, the box
    /// its record lies in. The payload is the record's struct-shape index.
    /// From its first crossing the VM's box reads and writes the native
    /// record, so both tiers share one record.
    DropValue(u32),
    /// A 2-element tuple RETURN whose elements are scalars / heap enums (the
    /// common `(Node, i64)` / `(i64, i64)` "build" shape). The compiled tier
    /// returns it as a pointer to a `gos_rt_aggr_alloc` block of two 8-byte
    /// slots; the trampoline reads each slot per its [`TupleElem`] kind (an
    /// `Enum` slot becomes an owning native handle) into a `Value::Tuple`, then
    /// shallow-frees the block. Return-only. Letting a tuple-returning
    /// constructor JIT keeps the values it produces native end to end.
    TupleReturn(TupleElems),
}

/// One element of a JIT-marshalled tuple return ([`JitKind::TupleReturn`]).
/// Mirrors the runtime's `NativeFieldKind` for the slot decode, but lives in
/// the codegen crate so `JitKind` stays self-contained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TupleElem {
    /// 64-bit integer slot.
    I64,
    /// 64-bit float slot (raw bits).
    F64,
    /// Boolean slot (non-zero = true).
    Bool,
    /// Unicode scalar slot (low 32 bits).
    Char,
    /// Heap string slot (tagged c-string pointer).
    Str,
    /// Heap enum slot; the payload is the VM shape-table index used to re-wrap
    /// the returned pointer as a native handle.
    Enum(u32),
}

/// The elements of a tuple a body answers through its result block, two to
/// [`TUPLE_RETURN_MAX`], one slot each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TupleElems {
    len: u8,
    elems: [TupleElem; TUPLE_RETURN_MAX],
}

/// The widest tuple a body answers through its result block.
pub const TUPLE_RETURN_MAX: usize = 4;

impl TupleElems {
    /// `elems` as a tuple return, or `None` outside two to
    /// [`TUPLE_RETURN_MAX`] elements.
    #[must_use]
    pub fn new(elems: &[TupleElem]) -> Option<Self> {
        if !(2..=TUPLE_RETURN_MAX).contains(&elems.len()) {
            return None;
        }
        let mut out = [TupleElem::I64; TUPLE_RETURN_MAX];
        out[..elems.len()].copy_from_slice(elems);
        Some(Self {
            len: u8::try_from(elems.len()).ok()?,
            elems: out,
        })
    }

    /// The elements in order.
    #[must_use]
    pub fn as_slice(&self) -> &[TupleElem] {
        &self.elems[..usize::from(self.len)]
    }
}

/// Raw handle for a JIT-compiled function: a fn pointer plus the
/// per-slot kinds that tell the dispatch trampoline how to marshal
/// arguments and the return value.
#[derive(Debug, Clone)]
pub struct JitFn {
    /// The Gossamer source name of the function. Mainly for
    /// `GOS_JIT_TRACE` diagnostics.
    pub name: std::sync::Arc<str>,
    /// Raw pointer to the entry of the compiled function. Valid for
    /// the lifetime of the owning [`JitArtifact`].
    pub ptr: *const u8,
    /// One [`JitKind`] per parameter, in source order.
    pub params: Box<[JitKind]>,
    /// The return slot's kind.
    pub returns: JitKind,
    /// `true` when the body's return value provably originates from a
    /// fresh allocation (a constructor, or a call to another fresh body)
    /// rather than a projection / passthrough of an enum parameter. The
    /// interpreter uses this to decide whether it may marshal a bytecode
    /// `Value::Variant` enum argument and free the temporary after the
    /// call: safe only when the native result can't alias the freed input.
    /// See `compute_returns_fresh`.
    pub returns_fresh: bool,
    /// For each parameter, the counted-box meta of every nested carrier node
    /// of its [`JitKind::Carrier`] shape, indexed by node; empty for any other
    /// parameter. The trampoline builds a nested carrier's box with the layout
    /// the compiled program declared for it, so the body may keep the box.
    pub carrier_box_metas: Box<[CarrierBoxMetas]>,
    /// `true` when `ptr` is an entry thunk taking every `f64` parameter as
    /// its bits in an integer word, so a caller needs one signature per
    /// arity rather than one per arrangement of float and integer
    /// parameters.
    pub word_params: bool,
}

// SAFETY: `ptr` is read-only from any thread, but the VM is
// single-threaded today. We do not implement Send/Sync for `JitFn`
// - anyone who copies it must keep it on the owning thread.

/// Emits one machine-readable admission summary per JIT compilation
/// attempt on stderr, gated on `GOS_JIT_STATS`. Verification harnesses read
/// the lines back to prove the Cranelift tier actually installed native
/// entries instead of silently running the whole program on bytecode.
fn report_jit_stats(compiled: usize) {
    if std::env::var_os("GOS_JIT_STATS").is_some() {
        eprintln!("gos-jit-stats: compiled={compiled}");
    }
}

/// The class of a static whose storage the VM reads and writes as its value,
/// or `None` when the VM holds the static in a representation of its own.
#[must_use]
pub fn shared_static_class(tcx: &TyCtxt, ty: Ty) -> Option<StaticClass> {
    match tcx.kind_of(ty) {
        TyKind::Int(int) if !int.is_wide() => Some(StaticClass::Int),
        TyKind::Float(_) => Some(StaticClass::Float),
        TyKind::Bool => Some(StaticClass::Bool),
        TyKind::Char => Some(StaticClass::Char),
        _ => None,
    }
}

/// Finds the program's storage for a static by its MIR symbol, adopting the
/// offered default when the program has none yet. `None` leaves the static
/// in the artifact's own data, which only a program run by one artifact can
/// use.
pub type StaticResolver<'r> =
    dyn Fn(&str, StaticStorage) -> Option<std::sync::Arc<StaticStorage>> + 'r;

/// The storage a static starts with: its constant initializer, or zeroed
/// words that the program's static initializer fills.
fn default_static_storage(tcx: &TyCtxt, sref: &gossamer_mir::StaticRef) -> StaticStorage {
    use gossamer_mir::ConstValue;
    if let Some(class) = shared_static_class(tcx, sref.ty) {
        let bits = match &sref.init {
            ConstValue::Int(n) => *n as u64,
            ConstValue::Bool(b) => u64::from(*b),
            ConstValue::Char(c) => u64::from(u32::from(*c)),
            ConstValue::Float(bits) => *bits,
            ConstValue::Unit | ConstValue::Str(_) => 0,
        };
        return StaticStorage::scalar(class, bits);
    }
    // An `i128` starts from its two words.
    let init = match &sref.init {
        ConstValue::Int(n) => n.to_le_bytes(),
        _ => [0; 16],
    };
    StaticStorage::new(
        crate::native::static_slot_count(tcx, sref.ty) as usize,
        &init,
    )
}

/// Owns finalized native allocations and a name → [`JitFn`] map.
/// Dropping the artifact frees every page that backs the function
/// pointers it has handed out, so the VM must hold the artifact
/// for as long as any compiled fn is reachable.
pub struct JitArtifact {
    /// The artifact's frames as the unwinder and the frame registry know
    /// them. Declared ahead of `heap` so they are forgotten before the code
    /// they describe is unmapped.
    _frames: Option<crate::jit_frames::FrameRegistration>,
    /// Shared allocation owner retained after the compiler module is dropped.
    /// Empty artifacts do not construct a native heap.
    heap: Option<std::sync::Arc<NativeCodeHeap>>,
    /// Compiled functions keyed by their Gossamer source name.
    /// Handles are immutable and are shared with the VM's dispatch map.
    /// Keeping one `Arc<JitFn>` per native entry avoids duplicating the
    /// signature vectors and names merely to install an override.
    pub functions: HashMap<std::sync::Arc<str>, std::sync::Arc<JitFn>>,
    /// Exact number of bytes Cranelift generated for the lowered user bodies
    /// in this artifact. It includes machine code, jump tables, and constant
    /// data in each function's finalized code buffer; it deliberately does
    /// not estimate executable-page allocation or unrelated runtime code.
    pub code_bytes: u64,
    /// Whether this artifact may be reused by another VM. Writable module
    /// data belongs to one VM instance, so artifacts containing `static mut`
    /// accessors must never cross that boundary.
    pub cacheable: bool,
    /// The program's storage for the statics this artifact's code addresses.
    _statics: Vec<std::sync::Arc<StaticStorage>>,
}

/// Deterministic static admission result for one MIR body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitBodyDecision {
    /// Source-level or mangled body name.
    pub name: String,
    /// Whether the body belongs to the transitive native compile set.
    pub admitted: bool,
    /// Stable machine-readable rejection categories.
    pub reasons: Vec<&'static str>,
}

impl std::fmt::Debug for JitArtifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The `module` field is intentionally omitted - its
        // pointer-shaped `Debug` output churns across runs and
        // adds no signal. `finish_non_exhaustive` documents the
        // skip in a clippy-blessed way.
        f.debug_struct("JitArtifact")
            .field("functions", &self.functions.keys().collect::<Vec<_>>())
            .field("code_bytes", &self.code_bytes)
            .field("cacheable", &self.cacheable)
            .field("detached", &self.is_detached())
            .finish_non_exhaustive()
    }
}

impl JitArtifact {
    /// Confirms that a non-empty artifact no longer retains its compiler
    /// module. This is public so integration and cross-platform CI tests can
    /// prove execution happens after module destruction.
    #[must_use]
    pub fn is_detached(&self) -> bool {
        self.heap.as_ref().is_none_or(|heap| heap.is_detached())
    }
}

/// Returns the names of user-defined bodies called by `body`.
/// User-function callees of `body`: by-name calls into known bodies
/// plus `FnRef` calls resolved through the def -> body-name map. The
/// second tuple slot reports an UNRESOLVABLE `FnRef` (a def with no
/// MIR body - e.g. a prelude scalar): such a body cannot be compiled
/// (the lowering refuses zero-stubs) and must be excluded.
/// A body named by a const-string operand, which is how a closure reaches
/// its code without a call terminator.
fn referenced_body<'a>(
    operand: &gossamer_mir::Operand,
    all_names: &std::collections::HashSet<&'a str>,
) -> Option<&'a str> {
    use gossamer_mir::{ConstValue, Operand};
    match operand {
        Operand::Const(ConstValue::Str(name)) => all_names.get(name.as_str()).copied(),
        _ => None,
    }
}

/// Bodies `body` names as a value (a closure, a function it passes on) rather
/// than calls, so code anywhere may invoke them.
fn body_value_refs<'a>(
    body: &Body,
    all_names: &std::collections::HashSet<&'a str>,
) -> Vec<&'a str> {
    use gossamer_mir::{Rvalue, StatementKind, Terminator};
    let mut refs = Vec::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { rvalue, .. } = &stmt.kind else {
                continue;
            };
            let operands: &[gossamer_mir::Operand] = match rvalue {
                Rvalue::Use(op) => std::slice::from_ref(op),
                Rvalue::Aggregate { operands, .. } => operands,
                Rvalue::CallIntrinsic { args, .. } => args,
                _ => &[],
            };
            refs.extend(
                operands
                    .iter()
                    .filter_map(|op| referenced_body(op, all_names)),
            );
        }
        if let Terminator::Call { args, .. } = &block.terminator {
            refs.extend(
                args.iter()
                    .filter_map(|arg| referenced_body(arg, all_names)),
            );
        }
    }
    refs
}

/// Bodies that read or write a static the VM keeps a value of its own for,
/// or call one that does.
fn bodies_reaching_unshared_statics<'a>(
    bodies: &'a [Body],
    tcx: &TyCtxt,
) -> std::collections::HashSet<&'a str> {
    let all_names: std::collections::HashSet<&str> =
        bodies.iter().map(|b| b.name.as_str()).collect();
    let by_last = names_by_last_segment(&all_names);
    let def_to_name: HashMap<u32, &str> = bodies
        .iter()
        .filter_map(|b| b.def.map(|d| (d.local, b.name.as_str())))
        .collect();
    let calls: Vec<(&str, Vec<&str>)> = bodies
        .iter()
        .map(|b| {
            (
                b.name.as_str(),
                body_user_calls(b, tcx, &all_names, &by_last, &def_to_name).0,
            )
        })
        .collect();
    let mut reaching: std::collections::HashSet<&str> = bodies
        .iter()
        .filter(|b| !body_unshared_static_symbols(b, tcx).is_empty())
        .map(|b| b.name.as_str())
        .collect();
    loop {
        let before = reaching.len();
        for (caller, callees) in &calls {
            if callees.iter().any(|callee| reaching.contains(callee)) {
                reaching.insert(caller);
            }
        }
        if reaching.len() == before {
            return reaching;
        }
    }
}

/// The bodies' names keyed by their last path segment, so a method named by
/// a shorter path (`Widget::decorate`) finds its candidates directly.
fn names_by_last_segment<'a>(
    all_names: &std::collections::HashSet<&'a str>,
) -> HashMap<&'a str, Vec<&'a str>> {
    let mut by_last: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
    for &name in all_names {
        let last = name.rsplit("::").next().unwrap_or(name);
        by_last.entry(last).or_default().push(name);
    }
    by_last
}

fn body_user_calls<'a>(
    body: &'a Body,
    tcx: &TyCtxt,
    all_names: &std::collections::HashSet<&'a str>,
    by_last: &HashMap<&'a str, Vec<&'a str>>,
    def_to_name: &HashMap<u32, &'a str>,
) -> (Vec<&'a str>, bool) {
    use gossamer_mir::{ConstValue, Operand, Terminator};
    // A closure reaches its body by address rather than through a call
    // terminator: the body is named in an operand and invoked indirectly. It
    // still has to travel into the same compile unit, or the module cannot
    // resolve the address at all.
    let mut calls = body_value_refs(body, all_names);
    let mut unresolved = false;
    for block in &body.blocks {
        let Terminator::Call { callee, args, .. } = &block.terminator else {
            continue;
        };
        // A value printed through its descriptor reaches each formatter the
        // descriptor names by address, so those travel into the unit too.
        if let Operand::Const(ConstValue::Str(name)) = callee
            && matches!(
                name.as_str(),
                "__concat" | "__debug" | "println" | "print" | "eprintln" | "eprint"
            )
        {
            let method = if name == "__debug" {
                "fmt"
            } else {
                "to_string"
            };
            for arg in args {
                for names in &crate::native::print_formatter_names(body, tcx, arg, method) {
                    if let Some(found) = names.iter().find_map(|n| all_names.get(n.as_str())) {
                        calls.push(found);
                    }
                }
            }
        }
        match callee {
            Operand::Const(ConstValue::Str(name)) if all_names.contains(name.as_str()) => {
                calls.push(name.as_str());
            }
            Operand::Const(ConstValue::Str(name)) => {
                let suffix = format!("::{name}");
                let last = name.rsplit("::").next().unwrap_or(name);
                let mut matching_methods = by_last
                    .get(last)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|candidate| candidate.ends_with(&suffix));
                match (matching_methods.next(), matching_methods.next()) {
                    (Some(method), None) => calls.push(method),
                    (Some(_), Some(_)) => unresolved = true,
                    _ => {}
                }
            }
            Operand::FnRef { def, .. } => match def_to_name.get(&def.local) {
                Some(name) => calls.push(name),
                None => unresolved = true,
            },
            _ => {}
        }
    }
    (calls, unresolved)
}

/// Whether every `Iterator`-typed local in `body` is one the body itself
/// constructed through a `gos_rt_lazy_iter_*` call.
///
/// The bytecode tier and the runtime both spell a lazy iterator as one word
/// of the same type, but the words are not interchangeable: one is a registry
/// index into a thread-local map, the other a heap pointer. A handle the body
/// built is the runtime's; one that arrives as a parameter, from a global, or
/// as another body's return may be either, and native code reading the wrong
/// one dereferences an index.
fn body_builds_every_iterator_local(body: &Body, tcx: &TyCtxt) -> bool {
    use gossamer_mir::{ConstValue, Operand, StatementKind, Terminator};
    let is_iter_local = |local: gossamer_mir::Local| {
        matches!(tcx.kind_of(body.local_ty(local)), TyKind::Iterator(_))
    };
    // A parameter or the return slot is by definition not built here.
    for index in 0..=body.arity {
        if is_iter_local(gossamer_mir::Local(index)) {
            return false;
        }
    }
    let mut built: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut assigned: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if !place.projection.is_empty() || !is_iter_local(place.local) {
                continue;
            }
            assigned.insert(place.local.0);
            // A copy of a handle the body already built carries the same
            // provenance; anything else is an unknown word.
            if let gossamer_mir::Rvalue::Use(Operand::Copy(source)) = rvalue
                && source.projection.is_empty()
                && built.contains(&source.local.0)
            {
                built.insert(place.local.0);
            }
        }
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && is_iter_local(destination.local)
        {
            assigned.insert(destination.local.0);
            if matches!(
                callee,
                Operand::Const(ConstValue::Str(name)) if name.starts_with("gos_rt_lazy_iter_")
            ) {
                built.insert(destination.local.0);
            }
        }
    }
    assigned.iter().all(|local| built.contains(local))
}

/// `true` when `body` holds a local representation the JIT cannot lower
/// faithfully as part of a promoted region.
/// A sentinel `DefId` naming a runtime container - `Set` / `BTreeSet`,
/// `Deque` / `Queue` / `Stack`, `MaxHeap` / `MinHeap` - whose value is the
/// handle word itself.
fn is_bare_container_handle(def_local: u32) -> bool {
    // 46 is `sync::MutexCell`: a pointer the body only ever hands to a
    // `gos_rt_mutex_cell_*` call, so a local holding one lowers as that pointer.
    // 26 is `regex::Pattern`, which is the same shape: the body only ever
    // hands it to a `gos_rt_regex_*` call. 17 is `signal::Notifier`, an index
    // the body hands to the `gos_rt_signal_*` calls. 27 and 63 are the
    // `bytes::Builder` and `bytes::Buffer` byte buffers and 42 is `rand::Rng`,
    // each a counted pointer the body hands to its own runtime calls.
    matches!(
        u32::MAX - def_local,
        7 | 17 | 18 | 19 | 26 | 27 | 28 | 30 | 31 | 32 | 42 | 46 | 63
    )
}

fn body_uses_unlowerable_local_repr(
    body: &Body,
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> bool {
    // A reference to a parameter-typed local is an address into this body's
    // own frame. A generic template hands it to whichever impl the
    // instantiation selected, and that callee is a separate admission
    // decision - one that stays on bytecode reads the address from a frame it
    // does not own. Keep the whole body on bytecode so both sides of the call
    // agree on where the receiver lives.
    let borrows_a_parameter_local = body.blocks.iter().any(|block| {
        block.stmts.iter().any(|stmt| {
            matches!(
                &stmt.kind,
                gossamer_mir::StatementKind::Assign {
                    rvalue: gossamer_mir::Rvalue::Ref { place, .. },
                    ..
                } if place.projection.is_empty()
                    && body
                        .locals
                        .get(place.local.0 as usize)
                        .is_some_and(|l| {
                            matches!(
                                tcx.kind_of(l.ty),
                                TyKind::Param { .. } | TyKind::Projection { .. }
                            )
                        })
            )
        })
    });
    if borrows_a_parameter_local {
        if std::env::var("GOS_JIT_TRACE").is_ok() {
            eprintln!("jit: parameter-borrow {} stays on bytecode", body.name);
        }
        return true;
    }
    if !body_builds_every_iterator_local(body, tcx) {
        if std::env::var("GOS_JIT_TRACE").is_ok() {
            eprintln!(
                "jit: {} holds a lazy iterator it did not build; stays on bytecode",
                body.name
            );
        }
        return true;
    }
    body.locals.iter().enumerate().any(|(idx, l)| {
        let hit = match tcx.kind_of(l.ty) {
            TyKind::Adt { def, .. } => {
                if def.local == u32::MAX {
                    return false;
                }
                if def.local == u32::MAX - 1 {
                    return !jit_option_locals_ok();
                }
                if tcx.is_inline_enum_ty(l.ty) {
                    return true;
                }
                // A runtime container's handle is one machine word the body
                // only ever passes to a runtime call, so a local holding one
                // lowers as the pointer it is.
                if is_bare_container_handle(def.local) {
                    return false;
                }
                // Opaque stdlib-handle sentinels (the high def-id band) that
                // carry no marshalling shape stay on bytecode; ordinary user
                // structs / enums (small def-ids) are lowerable even when they
                // are not all-scalar, so they are admitted as internal JIT'd
                // locals.
                let is_sentinel = def.local >= u32::MAX - 64;
                is_sentinel
                    && !tcx.is_rc_managed(l.ty)
                    && ty_to_kind(tcx, l.ty, enum_shapes, struct_shapes).is_none()
            }
            _ => false,
        };
        if hit && std::env::var("GOS_JIT_TRACE").is_ok() {
            eprintln!(
                "jit: unlowerable-local {} local#{idx} kind={:?}",
                body.name,
                tcx.kind_of(l.ty)
            );
        }
        hit
    })
}

/// Computes the minimal set of body names needed in the JIT module.
///
/// Starts from bodies whose param/return types support JIT promotion
/// AND can amortize the fixed compiler/runtime resident cost across
/// repeated native entries: recursive helpers. Tiny straight-line helpers
/// called from bytecode do not gain enough from native compilation to pay
/// the boundary and compiler setup costs. Loops in frames that are already
/// running cannot switch to native code without OSR, so they stay on
/// bytecode. From recursive roots the set BFS-expands to every user body
/// they transitively call so intra-module call references resolve.
#[allow(
    clippy::too_many_lines,
    reason = "admission, dependency closure, and rejection propagation form one fixpoint"
)]
fn jit_compile_set<'a>(
    bodies: &'a [Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> std::collections::HashSet<&'a str> {
    let all_names: std::collections::HashSet<&str> =
        bodies.iter().map(|b| b.name.as_str()).collect();
    let by_last = names_by_last_segment(&all_names);
    let body_map: HashMap<&str, &Body> = bodies.iter().map(|b| (b.name.as_str(), b)).collect();
    let def_to_name: HashMap<u32, &str> = bodies
        .iter()
        .filter_map(|b| b.def.map(|d| (d.local, b.name.as_str())))
        .collect();

    let mut graph: HashMap<&str, Vec<&str>> = HashMap::new();
    for b in bodies {
        let (calls, _) = body_user_calls(b, tcx, &all_names, &by_last, &def_to_name);
        graph.insert(b.name.as_str(), calls);
    }
    let reaches_self = |start: &str| -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut stack: Vec<&str> = graph.get(start).into_iter().flatten().copied().collect();
        while let Some(node) = stack.pop() {
            if node == start {
                return true;
            }
            if seen.insert(node)
                && let Some(succ) = graph.get(node)
            {
                stack.extend(succ.iter().copied());
            }
        }
        false
    };
    let loop_bodies: std::collections::HashSet<&str> = bodies
        .iter()
        .filter(|body| body_runs_hot(body))
        .map(|body| body.name.as_str())
        .collect();
    let reaches_loop_body = |start: &str| -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut stack: Vec<&str> = graph.get(start).into_iter().flatten().copied().collect();
        while let Some(node) = stack.pop() {
            if loop_bodies.contains(node) {
                return true;
            }
            if seen.insert(node)
                && let Some(succ) = graph.get(node)
            {
                stack.extend(succ.iter().copied());
            }
        }
        false
    };

    // Seed from recursive and loop-bearing bodies. Loop bodies are admitted
    // eagerly before their first invocation, including `main`, because they
    // cannot report backedge work or switch a live frame without OSR.
    // A body that is not itself hot but is reachable from one of those roots
    // is pulled in by the BFS below so intra-module call references resolve.
    let trace = std::env::var("GOS_JIT_TRACE").is_ok();
    let mut included: std::collections::HashSet<&str> = bodies
        .iter()
        .filter(|b| {
            let kinds = classify_body_kinds(b, tcx, enum_shapes, struct_shapes);
            let kinds_ok = kinds.is_ok();
            let unlowerable_local =
                body_uses_unlowerable_local_repr(b, tcx, enum_shapes, struct_shapes);
            let goroutine_hit = body_has_cross_goroutine_ops(b);
            let unsupported = body_jit_unsupported(b, tcx);
            let recursive = reaches_self(b.name.as_str());
            // Recursive aggregate transforms are safe to promote: ownership
            // of their result is described by `compute_returns_fresh`, and
            // the VM/native boundary uses that bit when lifting the return.
            // The former blanket rejection kept JSON/tree transforms in
            // bytecode even when every recursive call was otherwise
            // lowerable.
            let recursive_rc_return = false;
            let amortizes = recursive || body_runs_hot(b) || reaches_loop_body(b.name.as_str());
            if trace
                && (!kinds_ok
                    || unlowerable_local
                    || goroutine_hit
                    || unsupported
                    || recursive_rc_return)
            {
                eprintln!(
                    "jit: seed-reject {} (kinds_ok={kinds_ok} \
                     unlowerable_local={unlowerable_local} \
                     goroutine={goroutine_hit} \
                     unsupported={unsupported} \
                     recursive_rc_return={recursive_rc_return}){}",
                    b.name,
                    kinds
                        .as_ref()
                        .err()
                        .map_or(String::new(), |why| format!(": {why}"))
                );
            }
            kinds_ok
                && !unlowerable_local
                && !goroutine_hit
                && !unsupported
                && !recursive_rc_return
                && amortizes
        })
        .map(|b| b.name.as_str())
        .collect();

    let mut worklist: Vec<&str> = included.iter().copied().collect();
    while let Some(name) = worklist.pop() {
        let Some(body) = body_map.get(name) else {
            continue;
        };
        let (calls, _) = body_user_calls(body, tcx, &all_names, &by_last, &def_to_name);
        for callee in calls {
            let ok = body_map.get(callee).is_some_and(|b| {
                // A dependency pulled into the same native module never
                // crosses the VM trampoline. Its parameters and return may
                // therefore use the native aggregate ABI even when `JitKind`
                // cannot marshal that shape at a VM entry. Requiring
                // `body_kinds` here rejected callers such as n-body's hot
                // `main`, solely because its internal `energy(&[Body; 5])`
                // helper accepts a fixed-array reference.
                !body_uses_unlowerable_local_repr(b, tcx, enum_shapes, struct_shapes)
                    && !body_has_cross_goroutine_ops(b)
                    && !body_jit_unsupported(b, tcx)
            });
            if ok && included.insert(callee) {
                worklist.push(callee);
            }
        }
    }
    // Exclude bodies the lowering would hard-fail on (an FnRef to a
    // def with no MIR body), and propagate: a caller of an excluded
    // body is itself uncompilable. One bad body must not fail the
    // whole module.
    loop {
        let mut removed = false;
        let snapshot: Vec<&str> = included.iter().copied().collect();
        for name in snapshot {
            let Some(body) = body_map.get(name) else {
                continue;
            };
            let (calls, unresolved) =
                body_user_calls(body, tcx, &all_names, &by_last, &def_to_name);
            let calls_excluded = calls.iter().any(|c| !included.contains(c));
            let handles = body_crosses_handle_registries(body);
            if unresolved || calls_excluded || handles {
                if trace {
                    eprintln!(
                        "jit: propagate-reject {name} (unresolved={unresolved} \
                         excluded_callee={calls_excluded} handles={handles})"
                    );
                }
                included.remove(name);
                removed = true;
            }
        }
        if !removed {
            break;
        }
    }
    included
}

/// `true` when at least one body is worth promoting to native code:
/// it is JIT-promotable (scalar/enum-pointer signature) AND does
/// substantial work per cross-boundary call because it recurses or contains
/// a loop. The
/// in-process JIT's only speedup is eliding per-call
/// bytecode dispatch, which the VM<->native boundary marshalling
/// cancels for a tiny straight-line leaf called from bytecode. A program
/// with no worthy body gains nothing from preparing the native compiler,
/// so the interpreter consults this before invoking
/// [`compile_to_jit_for_promotion`] and stays on bytecode when it is
/// `false`. `compile_to_jit` itself stays unfiltered so its
/// compile-correctness is independently testable.
#[allow(
    clippy::implicit_hasher,
    reason = "single interp caller passes the same HashMap shape compile_to_jit uses"
)]
#[must_use]
pub fn has_worthy_jit_body(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> bool {
    let mut compile_set = jit_compile_set(bodies, tcx, enum_shapes, struct_shapes);
    restrict_static_leaky_bodies(
        &mut compile_set,
        bodies,
        tcx,
        enum_shapes,
        struct_shapes,
        &std::collections::HashSet::new(),
    );
    !compile_set.is_empty()
}

/// Returns the exact transitive body set retained for deferred promotion.
/// The interpreter uses this before storing its compiler snapshot so bodies
/// that are guaranteed to stay on bytecode do not remain resident until the
/// tier-up threshold fires.
#[allow(
    clippy::implicit_hasher,
    reason = "single interp caller passes the same HashMap shape compile_to_jit uses"
)]
#[must_use]
pub fn jit_compile_body_names(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> std::collections::HashSet<String> {
    jit_compile_body_names_with_vm_statics(
        bodies,
        tcx,
        enum_shapes,
        struct_shapes,
        &std::collections::HashSet::new(),
    )
}

/// [`jit_compile_body_names`] for a program already running: `vm_statics`
/// names the statics the VM has written, whose accessors stay interpreted.
#[allow(
    clippy::implicit_hasher,
    reason = "single interp caller passes the same HashMap shape compile_to_jit uses"
)]
#[must_use]
pub fn jit_compile_body_names_with_vm_statics(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
    vm_statics: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    let mut compile_set = jit_compile_set(bodies, tcx, enum_shapes, struct_shapes);
    restrict_static_leaky_bodies(
        &mut compile_set,
        bodies,
        tcx,
        enum_shapes,
        struct_shapes,
        vm_statics,
    );
    compile_set.into_iter().map(str::to_string).collect()
}

/// Returns admitted bodies that can amortize a VM-to-native entry. Other
/// bodies may still be compiled as link dependencies, but exposing those as
/// VM overrides adds boundary cost to tiny helpers such as random-number
/// steps called from an interpreted loop.
#[allow(
    clippy::implicit_hasher,
    reason = "single interp caller passes the same HashMap shape compile_to_jit uses"
)]
#[must_use]
pub fn jit_entry_body_names(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> std::collections::HashSet<String> {
    let admitted = jit_compile_body_names(bodies, tcx, enum_shapes, struct_shapes);
    jit_entry_body_names_with_admitted(bodies, tcx, &admitted)
}

/// [`jit_entry_body_names`] for a caller that already computed the admitted
/// set. The admission analysis walks the whole call graph, so a tier-up that
/// needs both sets derives it once and passes it here.
#[allow(
    clippy::implicit_hasher,
    reason = "single interp caller passes the set jit_compile_body_names returns"
)]
#[must_use]
pub fn jit_entry_body_names_with_admitted(
    bodies: &[Body],
    tcx: &TyCtxt,
    admitted: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    let all_names: std::collections::HashSet<&str> =
        bodies.iter().map(|body| body.name.as_str()).collect();
    let by_last = names_by_last_segment(&all_names);
    let def_to_name: HashMap<u32, &str> = bodies
        .iter()
        .filter_map(|body| body.def.map(|def| (def.local, body.name.as_str())))
        .collect();
    let graph: HashMap<&str, Vec<&str>> = bodies
        .iter()
        .map(|body| {
            let (calls, _) = body_user_calls(body, tcx, &all_names, &by_last, &def_to_name);
            (body.name.as_str(), calls)
        })
        .collect();
    let recursive = |start: &str| {
        let mut seen = std::collections::HashSet::new();
        let mut pending: Vec<&str> = graph.get(start).into_iter().flatten().copied().collect();
        while let Some(name) = pending.pop() {
            if name == start {
                return true;
            }
            if seen.insert(name)
                && let Some(callees) = graph.get(name)
            {
                pending.extend(callees.iter().copied());
            }
        }
        false
    };
    let reaching_statics = bodies_reaching_unshared_statics(bodies, tcx);
    let reaches_admitted_hot_body = |start: &str| {
        let mut seen = std::collections::HashSet::new();
        let mut pending: Vec<&str> = graph.get(start).into_iter().flatten().copied().collect();
        while let Some(name) = pending.pop() {
            let is_hot = bodies
                .iter()
                .find(|body| body.name == name)
                .is_some_and(|body| body_runs_hot(body) || recursive(name));
            if admitted.contains(name) && is_hot {
                return true;
            }
            if seen.insert(name)
                && let Some(callees) = graph.get(name)
            {
                pending.extend(callees.iter().copied());
            }
        }
        false
    };
    bodies
        .iter()
        .filter(|body| {
            let entry_compatible = admitted.contains(body.name.as_str())
                && !entry_copies_a_sequence(body, tcx)
                && !takes_serde_handle(body);
            // An admitted body that can reach a static the VM keeps its own
            // copy of is always an entry: compiled code uses the native cell,
            // so interpreted callers must run the compiled body too.
            entry_compatible
                && (body_runs_hot(body)
                    || recursive(body.name.as_str())
                    || reaches_admitted_hot_body(body.name.as_str())
                    || reaching_statics.contains(body.name.as_str()))
        })
        .map(|body| body.name.clone())
        .collect()
}

/// Returns the hot recursive SCC containing `trigger` plus the minimum
/// outbound user-body dependency closure required to link it. Unrelated hot
/// roots remain available for a later artifact instead of being pulled into
/// the first compilation.
#[allow(
    clippy::implicit_hasher,
    reason = "single interp caller passes the same HashMap shape compile_to_jit uses"
)]
#[must_use]
pub fn jit_compile_body_names_for_trigger(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
    trigger: &str,
) -> std::collections::HashSet<String> {
    fn reachable<'a>(
        graph: &HashMap<&'a str, Vec<&'a str>>,
        start: &'a str,
    ) -> std::collections::HashSet<&'a str> {
        let mut found = std::collections::HashSet::new();
        let mut pending = vec![start];
        while let Some(name) = pending.pop() {
            if found.insert(name)
                && let Some(callees) = graph.get(name)
            {
                pending.extend(callees.iter().copied());
            }
        }
        found
    }

    let admitted = jit_compile_body_names(bodies, tcx, enum_shapes, struct_shapes);
    if !admitted.contains(trigger) {
        return std::collections::HashSet::new();
    }
    let all_names: std::collections::HashSet<&str> =
        bodies.iter().map(|body| body.name.as_str()).collect();
    let by_last = names_by_last_segment(&all_names);
    let def_to_name: HashMap<u32, &str> = bodies
        .iter()
        .filter_map(|body| body.def.map(|def| (def.local, body.name.as_str())))
        .collect();
    let graph: HashMap<&str, Vec<&str>> = bodies
        .iter()
        .map(|body| {
            let (calls, _) = body_user_calls(body, tcx, &all_names, &by_last, &def_to_name);
            (body.name.as_str(), calls)
        })
        .collect();

    let from_trigger = reachable(&graph, trigger);
    let scc: std::collections::HashSet<&str> = from_trigger
        .iter()
        .copied()
        .filter(|candidate| reachable(&graph, candidate).contains(trigger))
        .collect();
    let mut selected = scc;
    let mut pending: Vec<&str> = selected.iter().copied().collect();
    while let Some(name) = pending.pop() {
        if let Some(callees) = graph.get(name) {
            for &callee in callees {
                if admitted.contains(callee) && selected.insert(callee) {
                    pending.push(callee);
                }
            }
        }
    }
    selected.into_iter().map(str::to_owned).collect()
}

/// Explains static JIT admission for every body in stable name order without
/// constructing a Cranelift module.
#[allow(
    clippy::implicit_hasher,
    reason = "single interp caller passes the same HashMap shape compile_to_jit uses"
)]
#[must_use]
pub fn jit_promotion_report(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> Vec<JitBodyDecision> {
    let admitted = jit_compile_body_names(bodies, tcx, enum_shapes, struct_shapes);
    let mut report: Vec<_> = bodies
        .iter()
        .map(|body| {
            let is_admitted = admitted.contains(body.name.as_str());
            let mut reasons = Vec::new();
            if !is_admitted {
                if body_kinds(body, tcx, enum_shapes, struct_shapes).is_none() {
                    reasons.push("unsupported-boundary");
                }
                if body_uses_unlowerable_local_repr(body, tcx, enum_shapes, struct_shapes) {
                    reasons.push("unsupported-local-representation");
                }
                if body_has_cross_goroutine_ops(body) {
                    reasons.push("cross-goroutine-state");
                }
                if body_jit_unsupported(body, tcx) {
                    reasons.push("unsupported-operation");
                }
                if reasons.is_empty() {
                    reasons.push("not-hot-or-not-in-promotable-closure");
                }
            }
            reasons.sort_unstable();
            reasons.dedup();
            JitBodyDecision {
                name: body.name.clone(),
                admitted: is_admitted,
                reasons,
            }
        })
        .collect();
    report.sort_by(|left, right| left.name.cmp(&right.name));
    report
}

/// Names of admitted bodies that must compile before their first call: a
/// loop-bearing body, because an already-running bytecode frame cannot switch
/// tiers without OSR, and a body that can reach a static the VM keeps a value
/// of its own for, because a frame of it running as bytecode would reach the
/// VM's copy, which compiled code never reads.
#[allow(
    clippy::implicit_hasher,
    reason = "single interp caller passes the same HashMap shape compile_to_jit uses"
)]
#[must_use]
pub fn jit_eager_loop_bodies(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> Vec<String> {
    let mut compile_set = jit_compile_set(bodies, tcx, enum_shapes, struct_shapes);
    restrict_static_leaky_bodies(
        &mut compile_set,
        bodies,
        tcx,
        enum_shapes,
        struct_shapes,
        &std::collections::HashSet::new(),
    );
    let reaching_statics = bodies_reaching_unshared_statics(bodies, tcx);
    bodies
        .iter()
        .filter(|body| {
            compile_set.contains(body.name.as_str())
                && (body_runs_hot(body) || reaching_statics.contains(body.name.as_str()))
        })
        .map(|body| body.name.clone())
        .collect()
}

/// Whether `body` makes or reads an `ffi::Handle` on a tier it could share
/// with bytecode. The VM keeps handles in a registry of its own values and
/// native code in the runtime's, so a handle is made and read on one tier:
/// every such body stays on bytecode. A loop-free `main` is the exception, as
/// its one call starts on bytecode before any entry is installed and stays
/// there; a `main` with a loop is compiled before that call.
fn body_crosses_handle_registries(body: &Body) -> bool {
    use gossamer_mir::{Rvalue, StatementKind};
    let uses_handles = body.blocks.iter().any(|block| {
        block.stmts.iter().any(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, .. },
                    ..
                } if name.starts_with("gos_rt_ffi_handle_")
            )
        })
    });
    uses_handles && (body.name != "main" || body_runs_hot(body))
}

/// `GOSSAMER_JIT_PROMOTE_ALL=1` treats every body as hot: each one the JIT
/// can lower compiles before its first call, a loop-free `main` included, so
/// the tier-parity walk puts straight-line programs through Cranelift too.
#[must_use]
pub fn promotes_every_body() -> bool {
    static PROMOTE_ALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PROMOTE_ALL.get_or_init(|| {
        std::env::var("GOSSAMER_JIT_PROMOTE_ALL").is_ok_and(|v| !v.is_empty() && v != "0")
    })
}

/// Whether `body` does enough work per entry to promote: a loop, or every
/// body under [`promotes_every_body`].
fn body_runs_hot(body: &Body) -> bool {
    promotes_every_body() || body_has_loop(body)
}

fn body_has_loop(body: &Body) -> bool {
    use gossamer_mir::Terminator;
    fn successors(term: &Terminator, out: &mut Vec<usize>) {
        out.clear();
        match term {
            Terminator::Goto { target } => out.push(target.0 as usize),
            Terminator::SwitchInt { arms, default, .. } => {
                for (_, b) in arms {
                    out.push(b.0 as usize);
                }
                out.push(default.0 as usize);
            }
            Terminator::Call {
                target: Some(b), ..
            } => out.push(b.0 as usize),
            Terminator::Assert { target, .. } | Terminator::Drop { target, .. } => {
                out.push(target.0 as usize);
            }
            Terminator::Return
            | Terminator::Unreachable
            | Terminator::Resume
            | Terminator::Panic { .. }
            | Terminator::Call { target: None, .. } => {}
        }
    }
    let n = body.blocks.len();
    let mut color = vec![0u8; n]; // 0 = white, 1 = grey, 2 = black
    let mut succ = Vec::new();
    for start in 0..n {
        if color[start] != 0 {
            continue;
        }
        color[start] = 1;
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        while let Some(&(node, idx)) = stack.last() {
            successors(&body.blocks[node].terminator, &mut succ);
            if idx < succ.len() {
                stack.last_mut().expect("nonempty stack").1 += 1;
                let next = succ[idx];
                if next >= n {
                    continue;
                }
                match color[next] {
                    0 => {
                        color[next] = 1;
                        stack.push((next, 0));
                    }
                    1 => return true,
                    _ => {}
                }
            } else {
                color[node] = 2;
                stack.pop();
            }
        }
    }
    false
}

/// Every `static mut` symbol read or written by `body`.
fn body_static_symbols(body: &Body) -> Vec<&str> {
    use gossamer_mir::{Rvalue, StatementKind};
    let mut out: Vec<&str> = Vec::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign {
                    rvalue: Rvalue::StaticLoad(sref),
                    ..
                } => out.push(sref.symbol.as_str()),
                StatementKind::StaticStore { target, .. } => out.push(target.symbol.as_str()),
                _ => {}
            }
        }
    }
    out
}

/// The statics `body` reads or writes whose VM copy is a value of the VM's
/// own; a scalar static is one cell for both tiers and is not listed.
fn body_unshared_static_symbols<'b>(body: &'b Body, tcx: &TyCtxt) -> Vec<&'b str> {
    use gossamer_mir::{Rvalue, StatementKind};
    let mut out: Vec<&str> = Vec::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            let sref = match &stmt.kind {
                StatementKind::Assign {
                    rvalue: Rvalue::StaticLoad(sref),
                    ..
                } => sref,
                StatementKind::StaticStore { target, .. } => target,
                _ => continue,
            };
            if shared_static_class(tcx, sref.ty).is_none() {
                out.push(sref.symbol.as_str());
            }
        }
    }
    out
}

/// Removes from `compile_set` every body that accesses a non-scalar
/// `static mut` shared with a body outside the set. A JIT-compiled body reads
/// and writes the static's native backing cell; a body left on the VM reads
/// and writes the VM's separate `Global::MutStatic` value (a scalar static is
/// one [`StaticStorage`] for both). Correctness requires every accessor
/// of a static to sit on the same side of the tier boundary, so if any accessor
/// is not compiled, none of them are - they all fall back to the VM's one
/// shared cell. A body that calls a removed body goes too, since compiled code
/// only calls compiled code. Iterated to a fixpoint because dropping one body
/// can strand another static's last remaining compiled accessor or caller.
fn restrict_static_leaky_bodies<'a>(
    compile_set: &mut std::collections::HashSet<&'a str>,
    bodies: &'a [Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
    vm_statics: &std::collections::HashSet<String>,
) {
    let mut accessors: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
    for b in bodies {
        for sym in body_unshared_static_symbols(b, tcx) {
            accessors.entry(sym).or_default().push(b.name.as_str());
        }
    }
    if accessors.is_empty() {
        return;
    }
    // A compiled body links its calls to other compiled bodies, so removing
    // an accessor removes every admitted body that calls it, in turn.
    let all_names: std::collections::HashSet<&str> =
        bodies.iter().map(|b| b.name.as_str()).collect();
    let by_last = names_by_last_segment(&all_names);
    let def_to_name: HashMap<u32, &str> = bodies
        .iter()
        .filter_map(|b| b.def.map(|d| (d.local, b.name.as_str())))
        .collect();
    let calls: HashMap<&str, Vec<&str>> = bodies
        .iter()
        .map(|b| {
            (
                b.name.as_str(),
                body_user_calls(b, tcx, &all_names, &by_last, &def_to_name).0,
            )
        })
        .collect();
    let mut callers: HashMap<&str, Vec<&str>> = HashMap::new();
    for (caller, callees) in &calls {
        for callee in callees {
            callers.entry(*callee).or_default().push(*caller);
        }
    }
    // The VM reaches a compiled body only through an entry, and an entry needs
    // a signature the boundary can marshal. An accessor interpreted code can
    // call that has no such signature runs as bytecode there, against the
    // VM's cell.
    let native_capable: std::collections::HashSet<&str> = bodies
        .iter()
        .filter(|b| {
            body_kinds(b, tcx, enum_shapes, struct_shapes).is_some()
                && !entry_copies_a_sequence(b, tcx)
        })
        .map(|b| b.name.as_str())
        .collect();
    // The VM itself invokes `main`, the static initializers, and any body
    // named as a value.
    let roots: std::collections::HashSet<&str> = bodies
        .iter()
        .flat_map(|b| body_value_refs(b, &all_names))
        .chain(
            bodies
                .iter()
                .map(|b| b.name.as_str())
                .filter(|n| *n == "main" || n.starts_with("__gos_static_init")),
        )
        .collect();
    // Only bodies this restriction removes can strand a caller: the set it
    // receives is already closed under the calls compiled code makes.
    let mut removed: std::collections::HashSet<&str> = std::collections::HashSet::new();
    loop {
        // Every compiled body that can reach a static is an entry and compiles
        // before its first call (`jit_entry_body_names_with_admitted`,
        // `jit_eager_loop_bodies`), so the bodies that run as bytecode are
        // those outside the set and the ones without an entry that a VM root
        // or another bytecode body reaches.
        let mut bytecode: std::collections::HashSet<&str> = bodies
            .iter()
            .map(|b| b.name.as_str())
            .filter(|n| !compile_set.contains(n))
            .collect();
        loop {
            let before = bytecode.len();
            for b in bodies {
                let n = b.name.as_str();
                if !native_capable.contains(n)
                    && (roots.contains(n)
                        || callers
                            .get(n)
                            .is_some_and(|cs| cs.iter().any(|c| bytecode.contains(c))))
                {
                    bytecode.insert(n);
                }
            }
            if bytecode.len() == before {
                break;
            }
        }
        let mut to_remove: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (symbol, bods) in &accessors {
            // A static the VM has already written holds its value in the VM's
            // representation, which compiled code cannot read.
            let split = vm_statics.contains(*symbol) || bods.iter().any(|n| bytecode.contains(n));
            if split {
                for n in bods {
                    if compile_set.contains(n) {
                        to_remove.insert(*n);
                    }
                }
            }
        }
        for (caller, callees) in &calls {
            if compile_set.contains(caller) && callees.iter().any(|callee| removed.contains(callee))
            {
                to_remove.insert(caller);
            }
        }
        if to_remove.is_empty() {
            break;
        }
        for n in to_remove {
            compile_set.remove(n);
            removed.insert(n);
        }
    }
}

/// Compiles every body in `bodies` through cranelift-jit and returns
/// the resulting handle table. This is the low-level compiler entry
/// point used by tests and diagnostics: it deliberately does not apply
/// the VM's promotion cost model, so simple straight-line functions
/// still exercise the backend.
///
/// Functions whose codegen path errors, or whose ABI shape is not
/// supported by the dispatch trampoline, are silently skipped - the VM's
/// existing bytecode dispatch picks them up.
#[allow(
    clippy::implicit_hasher,
    reason = "single internal caller; generalizing the hasher adds a type parameter for nothing"
)]
pub fn compile_to_jit(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> Result<JitArtifact> {
    if bodies.is_empty() {
        report_jit_stats(0);
        return Ok(JitArtifact {
            _frames: None,
            heap: None,
            functions: HashMap::new(),
            code_bytes: 0,
            cacheable: true,
            _statics: Vec::new(),
        });
    }
    compile_bodies(bodies, tcx, enum_shapes, struct_shapes, &|_, _| None)
}

/// Compiles only the bodies the bytecode VM should promote at runtime.
///
/// This entry point applies the JIT RAM cost model before constructing a
/// Cranelift module. Short programs and once-entered loops that cannot
/// amortize Cranelift's fixed resident footprint return an empty
/// artifact without instantiating the JIT backend.
#[allow(
    clippy::implicit_hasher,
    reason = "single internal caller; generalizing the hasher adds a type parameter for nothing"
)]
pub fn compile_to_jit_for_promotion(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> Result<JitArtifact> {
    compile_to_jit_for_promotion_owned(
        bodies.to_vec(),
        tcx,
        enum_shapes,
        struct_shapes,
        &std::collections::HashSet::new(),
        &|_, _| None,
    )
}

/// Ownership-taking promotion path. This avoids cloning the retained MIR
/// snapshot when the compiling VM is its sole owner.
#[allow(
    clippy::implicit_hasher,
    reason = "single interp caller passes the same HashMap shape compile_to_jit uses"
)]
pub fn compile_to_jit_for_promotion_owned(
    mut bodies: Vec<Body>,
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
    vm_statics: &std::collections::HashSet<String>,
    statics: &StaticResolver<'_>,
) -> Result<JitArtifact> {
    // Decide the compile set BEFORE touching Cranelift. When no body is
    // worth promoting, return an empty artifact without instantiating the JIT
    // module. That avoids preparing the native compiler for programs that
    // would stay on bytecode either way.
    let mut compile_set = jit_compile_set(&bodies, tcx, enum_shapes, struct_shapes);
    // Keep every accessor of a `static mut` on the same tier: a compiled body
    // uses the static's native cell, a VM body its `Global::MutStatic` cell.
    restrict_static_leaky_bodies(
        &mut compile_set,
        &bodies,
        tcx,
        enum_shapes,
        struct_shapes,
        vm_statics,
    );
    if compile_set.is_empty() {
        report_jit_stats(0);
        return Ok(JitArtifact {
            _frames: None,
            heap: None,
            functions: HashMap::new(),
            code_bytes: 0,
            cacheable: true,
            _statics: Vec::new(),
        });
    }

    // Pre-filter: only compile bodies reachable from JIT-promotable roots.
    // Bodies whose param/return types can't be marshalled through the
    // trampoline (aggregates, closures) will never be promoted - compiling
    // them wastes Cranelift IR capacity. The BFS in
    // `jit_compile_set` already found the transitive closure of user-function
    // calls from the promotable roots so inter-body calls resolve. Clone only
    // the bodies we'll actually compile.
    let compile_names: std::collections::HashSet<String> =
        compile_set.into_iter().map(str::to_string).collect();
    bodies.retain(|body| compile_names.contains(body.name.as_str()));
    let filtered = bodies;

    compile_bodies_dropping_failures(filtered, tcx, enum_shapes, struct_shapes, statics)
}

/// Compiles `bodies`, dropping any single body whose lowering fails and
/// retrying with the rest. A body the codegen cannot lower runs on the
/// bytecode VM, which is the reference semantics either way; abandoning the
/// whole module instead would take every unrelated hot body down with it.
fn compile_bodies_dropping_failures(
    mut bodies: Vec<Body>,
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
    statics: &StaticResolver<'_>,
) -> Result<JitArtifact> {
    let trace = std::env::var("GOS_JIT_TRACE").is_ok();
    loop {
        let err = match compile_bodies(&bodies, tcx, enum_shapes, struct_shapes, statics) {
            Ok(artifact) => return Ok(artifact),
            Err(err) => err,
        };
        // The failure names its body when it came from IR construction or
        // Cranelift compilation; anything else is module-wide and retrying
        // would only repeat it.
        let Some(failed) = err
            .downcast_ref::<FailedBody>()
            .map(|FailedBody(name)| name.clone())
        else {
            return Err(err);
        };
        if trace {
            eprintln!("jit: module build failed ({err:#}); retrying without {failed}");
        }
        // Dropping a body sends it to the VM; re-run the static-mut
        // connectivity check so no compiled body is left sharing a static
        // with a now-interpreted one.
        let mut retry_set: std::collections::HashSet<&str> = bodies
            .iter()
            .map(|body| body.name.as_str())
            .filter(|name| *name != failed)
            .collect();
        if retry_set.len() == bodies.len() {
            return Err(err);
        }
        restrict_static_leaky_bodies(
            &mut retry_set,
            &bodies,
            tcx,
            enum_shapes,
            struct_shapes,
            &std::collections::HashSet::new(),
        );
        let retry_names: std::collections::HashSet<String> =
            retry_set.into_iter().map(str::to_string).collect();
        bodies.retain(|body| retry_names.contains(body.name.as_str()));
        if bodies.is_empty() {
            return Ok(JitArtifact {
                _frames: None,
                heap: None,
                functions: HashMap::new(),
                code_bytes: 0,
                cacheable: true,
                _statics: Vec::new(),
            });
        }
    }
}

/// Builds one finalised cranelift [`JitArtifact`] from an already-filtered
/// body set. Separated from [`compile_to_jit`] so a whole-module lowering
/// failure (an un-lowerable `main`) can be retried against a reduced set
/// rather than switching the JIT off for every body.
#[allow(
    clippy::implicit_hasher,
    reason = "single internal caller; generalizing the hasher adds a type parameter for nothing"
)]
fn compile_bodies(
    filtered: &[Body],
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
    statics: &StaticResolver<'_>,
) -> Result<JitArtifact> {
    // The module resolves foreign symbols only as it finalizes, and fails
    // there by panicking; a body naming one no library defines runs on the
    // VM, which reports it.
    if let Some(name) = body_with_unresolved_foreign_symbol(filtered) {
        return Err(anyhow!("unresolved foreign symbol").context(FailedBody(name)));
    }
    let heap = NativeCodeHeap::new();
    let built = lower_jit_module(filtered, tcx, &heap, statics)?;
    let (mut module, mut lowered) = (built.module, built.lowered);

    let carrier_thunks = emit_carrier_thunks(
        &mut module,
        filtered,
        &lowered.function_ids_by_name,
        (tcx, enum_shapes, struct_shapes),
        &mut lowered.frames,
    )?;

    module
        .finalize_definitions()
        .map_err(|e| anyhow!("jit finalize: {e}"))?;
    let frames = register_frames(&module, &heap, std::mem::take(&mut lowered.frames));
    if std::env::var_os("GOS_JIT_TRACE").is_some() {
        trace_placements(&module, &lowered.function_ids_by_name);
    }

    let body_name_set: std::collections::HashSet<&str> =
        filtered.iter().map(|b| b.name.as_str()).collect();
    let returns_fresh = compute_returns_fresh(filtered, tcx);
    let trace = std::env::var("GOS_JIT_TRACE").is_ok();
    let mut functions = HashMap::new();
    for body in filtered {
        let Some(id) = lowered.function_ids_by_name.get(&body.name).copied() else {
            if trace {
                eprintln!("jit: entry-skip {} (not lowered)", body.name);
            }
            continue;
        };
        let Some((params, returns)) = body_kinds(body, tcx, enum_shapes, struct_shapes) else {
            // Some param/return type isn't a primitive scalar - the
            // dispatch trampoline can't marshal it, so the VM will
            // fall back to bytecode for this fn.
            if trace {
                eprintln!("jit: entry-skip {} (unsupported boundary)", body.name);
            }
            continue;
        };
        let Some(carrier_box_metas) = param_carrier_box_metas(body, tcx, &params) else {
            if trace {
                eprintln!("jit: entry-skip {} (unsupported boundary)", body.name);
            }
            continue;
        };
        if body_calls_jit_unsafe(body, &built.runtime_symbol_set, &body_name_set) {
            // Body invokes something cranelift would lower as the
            // "soft-zero stub" at native.rs (~line 2099): unknown
            // by-name calls that aren't in the runtime symbol table
            // and aren't user-defined bodies. The stub silently
            // zeroes the destination, scrambling the program state.
            // Skip the JIT entry so the bytecode VM keeps semantics
            // intact for this function. The most common offenders
            // are closure-callback methods (`sort_by`, `sort_by_key`,
            // `map`, `filter`) plus any other user-facing helper
            // wired in the interpreter but not yet in the codegen
            // dispatch table.
            if trace {
                eprintln!("jit: entry-skip {} (unsafe call)", body.name);
            }
            continue;
        }
        if body_jit_unsupported(body, tcx) {
            // Uses a `&mut` param or passes a closure to a higher-order
            // call - shapes the trampoline / codegen mishandle. Keep the
            // body on bytecode so its semantics stay correct.
            if trace {
                eprintln!("jit: entry-skip {} (unsupported operation)", body.name);
            }
            continue;
        }
        // A body that takes or answers a carrier dispatches through its entry
        // thunk; every other body is called directly.
        let ptr = match carrier_thunks.get(&body.name) {
            Some(thunk) => module.get_finalized_function(thunk.id),
            None => module.get_finalized_function(id),
        };
        #[allow(
            clippy::arc_with_non_send_sync,
            reason = "JIT pointers remain thread-confined; Arc shares immutable metadata with the VM override map"
        )]
        let name: std::sync::Arc<str> = body.name.as_str().into();
        #[allow(
            clippy::arc_with_non_send_sync,
            reason = "JIT pointers remain thread-confined; Arc shares immutable metadata with the VM override map"
        )]
        let handle = std::sync::Arc::new(JitFn {
            name: std::sync::Arc::clone(&name),
            ptr,
            params: params.into_boxed_slice(),
            returns,
            returns_fresh: returns_fresh.get(&body.name).copied().unwrap_or(false),
            carrier_box_metas,
            word_params: carrier_thunks
                .get(&body.name)
                .is_some_and(|thunk| thunk.word_params),
        });
        functions.insert(name, handle);
    }

    // Ordinary `JITModule` drop releases declarations, symbol maps, the ISA,
    // compiled-blob relocation metadata, and the provider adapter. It does
    // not call `free_memory`; the artifact's shared heap owns those mappings.
    drop(module);
    heap.mark_detached();

    report_jit_stats(functions.len());
    Ok(JitArtifact {
        _frames: Some(frames),
        heap: Some(heap),
        functions,
        code_bytes: lowered.emitted_code_bytes,
        cacheable: !filtered
            .iter()
            .any(|body| !body_static_symbols(body).is_empty()),
        _statics: built.statics,
    })
}

/// A JIT module with its bodies lowered but not yet finalized.
struct LoweredJitModule {
    module: JITModule,
    runtime_symbol_set: std::collections::HashSet<&'static str>,
    lowered: crate::native::LoweredProgram,
    /// The program's storage for the statics the module imports.
    statics: Vec<std::sync::Arc<StaticStorage>>,
}

/// Lowers `filtered` into a fresh JIT module whose statics address the
/// program's storage.
fn lower_jit_module(
    filtered: &[Body],
    tcx: &TyCtxt,
    heap: &std::sync::Arc<NativeCodeHeap>,
    statics: &StaticResolver<'_>,
) -> Result<LoweredJitModule> {
    let storage = program_static_storage(filtered, tcx, statics);
    let (mut module, runtime_symbol_set) = jit_module(filtered, heap, &storage)?;
    let imported_statics: std::sync::Arc<std::collections::HashSet<String>> =
        std::sync::Arc::new(storage.keys().cloned().collect());
    // Rename the user's `main` to `gos_main` in the JIT's symbol
    // table. The host binary already exports `main` (the Rust
    // runtime's entry point); declaring a second `Linkage::Local`
    // `main` produced flaky SIGILLs on bring-up. The lookup map
    // we hand back to the VM keeps the original Gossamer name as
    // the key, so dispatch is unaffected.
    let lowered = lower_program_serial(
        &mut module,
        filtered,
        tcx,
        Some("gos_main"),
        &imported_statics,
    )?;
    Ok(LoweredJitModule {
        module,
        runtime_symbol_set,
        lowered,
        statics: storage.into_values().collect(),
    })
}

/// The program's storage for every static `bodies` address, by MIR symbol.
fn program_static_storage(
    bodies: &[Body],
    tcx: &TyCtxt,
    statics: &StaticResolver<'_>,
) -> HashMap<String, std::sync::Arc<StaticStorage>> {
    let mut storage = HashMap::new();
    for sref in bodies
        .iter()
        .flat_map(crate::native::collect_body_static_refs)
    {
        if !storage.contains_key(&sref.symbol)
            && let Some(cell) = statics(&sref.symbol, default_static_storage(tcx, sref))
        {
            storage.insert(sref.symbol.clone(), cell);
        }
    }
    storage
}

/// A JIT module whose code lives in `heap` and whose symbols resolve to the
/// runtime, the binding crates, the program's static storage, and the foreign
/// libraries `filtered` links, with the names of the runtime and binding
/// symbols it registered.
fn jit_module(
    filtered: &[Body],
    heap: &std::sync::Arc<NativeCodeHeap>,
    statics: &HashMap<String, std::sync::Arc<StaticStorage>>,
) -> Result<(JITModule, std::collections::HashSet<&'static str>)> {
    let isa = build_native_isa(false, true)?;
    let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    builder.memory_provider(Box::new(NativeCodeHeap::provider(heap)));
    for (symbol, cell) in statics {
        builder.symbol(symbol.clone(), cell.addr());
    }
    let mut runtime_symbol_set = register_runtime_symbols(&mut builder);
    // A binding loaded on demand is resolved when a body calling it is
    // finalized, so a program whose JIT never compiles such a body never
    // loads the library for the JIT.
    runtime_symbol_set.extend(crate::native_symbols::lazy_binding_symbol_names());
    let libraries = foreign_libraries(filtered);
    builder.symbol_lookup_fn(Box::new(move |name| {
        if name.starts_with("gos_binding_")
            && let Some(addr) = crate::native_symbols::resolve_lazy_binding_symbol(name)
        {
            return Some(addr);
        }
        gossamer_runtime::c_abi::ffi::resolve_symbol(name, &libraries)
    }));
    Ok((JITModule::new(builder), runtime_symbol_set))
}

/// Registers the finalized functions of `module` with the unwinder and the
/// frame registry, with any record the unwinder addresses relative to the
/// code placed in `heap` beside it.
fn register_frames(
    module: &JITModule,
    heap: &NativeCodeHeap,
    frames: Vec<crate::jit_frames::FunctionFrames>,
) -> crate::jit_frames::FrameRegistration {
    let placed = frames
        .into_iter()
        .map(|frames| (module.get_finalized_function(frames.id) as usize, frames))
        .collect();
    crate::jit_frames::register(cranelift_module::Module::isa(module), placed, &|bytes| {
        heap.place_read_only(bytes).ok()
    })
}

/// Prints where each body landed, so a native fault address names its body.
fn trace_placements(
    module: &JITModule,
    function_ids_by_name: &HashMap<String, cranelift_module::FuncId>,
) {
    let mut addresses: Vec<(usize, &String)> = function_ids_by_name
        .iter()
        .map(|(name, id)| (module.get_finalized_function(*id) as usize, name))
        .collect();
    addresses.sort_unstable();
    for (address, name) in addresses {
        eprintln!("jit: placed {name} at {address:#x}");
    }
}

/// Wraps each body that takes or answers a two-word carrier in an entry thunk,
/// keyed by the body's name.
///
/// A carrier crosses a Cranelift body as an `i128` by value, which the Rust
/// trampoline passes and reads in registers the Windows x64 ABI disagrees
/// with, so each such body is dispatched through a thunk that moves its
/// carriers through pointers (see `emit_carrier_entry_thunk`).
fn emit_carrier_thunks(
    module: &mut JITModule,
    filtered: &[Body],
    function_ids_by_name: &HashMap<String, cranelift_module::FuncId>,
    (tcx, enum_shapes, struct_shapes): (&TyCtxt, &HashMap<u32, u32>, &HashMap<Ty, u32>),
    frames: &mut Vec<crate::jit_frames::FunctionFrames>,
) -> Result<HashMap<String, EntryThunk>> {
    let mut carrier_thunks = HashMap::new();
    for body in filtered {
        let Some((params, returns)) = body_kinds(body, tcx, enum_shapes, struct_shapes) else {
            continue;
        };
        let crosses_carrier = matches!(
            returns,
            JitKind::ResultEnumPtr(_) | JitKind::Carrier(_) | JitKind::Wide { .. }
        ) || params
            .iter()
            .any(|kind| matches!(kind, JitKind::Carrier(_) | JitKind::Wide { .. }));
        // The trampoline has a signature for every arrangement of float and
        // integer parameters only up to seven of them; past that, floats
        // cross as words and every arity needs one.
        let word_params = params.len() >= WORD_PARAMS_ARITY
            && params.iter().any(|kind| matches!(kind, JitKind::F64));
        if !crosses_carrier && !word_params {
            continue;
        }
        let Some(&body_id) = function_ids_by_name.get(&body.name) else {
            continue;
        };
        let (thunk_id, thunk_frames) =
            crate::native::emit_carrier_entry_thunk(module, body_id, &body.name, word_params)?;
        carrier_thunks.insert(
            body.name.clone(),
            EntryThunk {
                id: thunk_id,
                word_params,
            },
        );
        frames.push(thunk_frames);
    }
    Ok(carrier_thunks)
}

/// The parameter count from which a body's `f64` parameters cross the entry
/// as integer words.
const WORD_PARAMS_ARITY: usize = 8;

/// An entry thunk the trampoline calls in place of a body.
#[derive(Clone, Copy)]
struct EntryThunk {
    id: cranelift_module::FuncId,
    /// Whether the thunk takes the body's `f64` parameters as integer words.
    word_params: bool,
}

/// Option uses the same two-word discriminant/payload carrier already handled
/// for inline variants. Keeping it admitted avoids rejecting an otherwise
/// scalar loop merely because one local represents `Some` or `None`.
const fn jit_option_locals_ok() -> bool {
    true
}

/// Splits a comma-separated `GOS_JIT_ONLY` / `GOS_JIT_SKIP` value into a
/// set of trimmed, non-empty function names.
/// Returns `true` when `body` contains a `Call(Const(Str(name)))`
/// whose `name` cranelift would lower as the "soft-zero stub"
/// (native.rs ~line 2099) - i.e. neither a registered runtime
/// symbol nor a user-defined body name nor a recognised
/// variant-constructor / qualified-path shape. The stub silently
/// zeroes the destination, so JIT-promoting such a body would
/// corrupt every program that exercises that call.
///
/// Only names with a proven lowering are accepted. String shape is not a
/// callable registry: qualified and capitalized unknowns are hard errors in
/// native lowering and must be rejected here too.
fn body_calls_jit_unsafe(
    body: &Body,
    runtime_symbols: &std::collections::HashSet<&'static str>,
    body_names: &std::collections::HashSet<&str>,
) -> bool {
    use gossamer_mir::{ConstValue, Operand, Terminator};
    for block in &body.blocks {
        let Terminator::Call { callee, .. } = &block.terminator else {
            continue;
        };
        let Operand::Const(ConstValue::Str(name)) = callee else {
            continue;
        };
        let n = name.as_str();
        if runtime_symbols.contains(n) {
            continue;
        }
        if body_names.contains(n) {
            continue;
        }
        // Bare prelude intrinsics the cranelift backend lowers directly
        // (`intrinsic_io_math.rs`): the `println!` family and `panic`. They
        // are not registered runtime symbols. A native frame that panics is
        // named in the trace through its registered unwind info, as a fault
        // a runtime shim raises already is.
        if matches!(n, "println" | "print" | "eprintln" | "eprint" | "panic") {
            continue;
        }
        if matches!(
            n,
            "math::sqrt"
                | "math::sin"
                | "math::cos"
                | "math::ln"
                | "math::log"
                | "math::exp"
                | "math::abs"
                | "math::floor"
                | "math::ceil"
                // A float's `.abs()` under its method name, lowered as
                // `math::abs`.
                | "abs"
        ) {
            continue;
        }
        // Variant constructors and qualified stdlib/core constructors have
        // dedicated native lowering arms. Do not reject hot bodies just because
        // they allocate a local Vec/U8Vec before entering the loop.
        let starts_uppercase = n.chars().next().is_some_and(char::is_uppercase);
        if matches!(n, "Ok" | "Err" | "Some" | "None") || starts_uppercase || n.contains("::") {
            continue;
        }
        // Compiler-internal intrinsics always have a dedicated cranelift
        // lowering arm, so a body calling one is JIT-safe: the
        // double-underscore family (`__concat` for `format!`) and the
        // `gos_`-namespaced aggregate / enum / alloc intrinsics
        // (`gos_load`, `gos_store`, `gos_enum_*`, `gos_rc_alloc*`,
        // `gos_alloc`, `gos_fn_addr`) - emitted as terminator calls when an
        // aggregate load/store feeds a successor block. (`gos_rt_*` runtime
        // shims are already covered by `runtime_symbols` above.)
        if n.starts_with("__") || n.starts_with("gos_") {
            continue;
        }
        if std::env::var("GOS_JIT_TRACE").is_ok() {
            eprintln!("jit: unsafe call in {}: {n}", body.name);
        }
        return true;
    }
    false
}

/// Whether a value of `ty` carries a `Vec` or slice of a payload-bearing
/// enum, directly or through an aggregate it holds. Such a value cannot be
/// handed back from a native body until its lift path retains each element.
fn ty_carries_payload_enum_vec(tcx: &TyCtxt, ty: Ty) -> bool {
    fn walk(tcx: &TyCtxt, ty: Ty, seen: &mut Vec<Ty>) -> bool {
        if seen.contains(&ty) {
            return false;
        }
        seen.push(ty);
        match tcx.kind_of(ty) {
            TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. } => {
                tcx.is_payload_enum(*elem) || walk(tcx, *elem, seen)
            }
            TyKind::Tuple(elems) => elems.iter().any(|elem| walk(tcx, *elem, seen)),
            TyKind::HashMap { key, value, .. } => walk(tcx, *key, seen) || walk(tcx, *value, seen),
            TyKind::Adt { def, substs } => {
                let def = *def;
                // `Option<T>` / `Result<T, E>` carry their payload in the
                // substitution; a user aggregate carries it in its fields.
                let args = substs.types();
                if args.iter().any(|arg| walk(tcx, *arg, seen)) {
                    return true;
                }
                if let Some(fields) = tcx.struct_field_tys(def)
                    && fields.to_vec().iter().any(|f| walk(tcx, *f, seen))
                {
                    return true;
                }
                tcx.enum_variant_tys(def).is_some_and(|variants| {
                    variants
                        .to_vec()
                        .iter()
                        .any(|fields| fields.iter().any(|f| walk(tcx, *f, seen)))
                })
            }
            TyKind::Ref { inner, .. } => walk(tcx, *inner, seen),
            TyKind::Nominal { repr, .. } => walk(tcx, *repr, seen),
            _ => false,
        }
    }
    walk(tcx, ty, &mut Vec::new())
}

/// Whether entering `body` from the VM copies a whole vector across the
/// boundary for a call whose own work need not be proportional to it.
///
/// A `&mut` sequence is built from the caller's binding and read back into it,
/// and a `Vec<u8>` is repacked from the VM's byte storage, so each entry costs
/// the vector's length however little the body reads or writes. A bytecode
/// loop calling such a helper would pay that per call, where the bytecode
/// callee pays only for what it touches. A compiled caller hands the vector
/// over as the handle it already holds, so the body is still compiled for it.
/// Whether `body` reads or writes through a typed-serde handle its caller
/// passes. The bytecode VM names a reader or writer by a slot in its own table
/// and compiled code by the runtime's address for it, so such a body runs on
/// the tier its caller runs on: compiled code calls it natively, and the VM
/// keeps it in bytecode.
fn takes_serde_handle(body: &Body) -> bool {
    use gossamer_mir::{Operand, Rvalue, StatementKind, Terminator};
    let is_param = |op: Option<&Operand>| {
        matches!(op, Some(Operand::Copy(place))
            if place.projection.is_empty() && (1..=body.arity).contains(&place.local.0))
    };
    body.blocks.iter().any(|block| {
        let terminator = matches!(&block.terminator, Terminator::Call {
                callee: Operand::Const(gossamer_mir::ConstValue::Str(name)),
                args,
                ..
            } if name.starts_with("gos_rt_serde_") && is_param(args.first()));
        terminator
            || block.stmts.iter().any(|stmt| {
                matches!(&stmt.kind, StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if name.starts_with("gos_rt_serde_") && is_param(args.first()))
            })
    })
}

fn entry_copies_a_sequence(body: &Body, tcx: &TyCtxt) -> bool {
    (1..=body.arity).any(|pidx| {
        let ty = body.local_ty(gossamer_mir::Local(pidx));
        // A byte view lends the caller's storage, so its entry copies nothing.
        let mut_seq = matches!(
            tcx.kind_of(ty),
            TyKind::Ref { mutability: gossamer_types::Mutbl::Mut, inner }
                if matches!(tcx.kind_of(*inner), TyKind::Vec(_) | TyKind::Slice(_))
        ) && !matches!(
            ty_to_kind(tcx, ty, &HashMap::new(), &HashMap::new()),
            Some(JitKind::BytesView)
        );
        mut_seq
            || matches!(
                param_kind(body, tcx, pidx, &HashMap::new(), &HashMap::new()),
                Some(JitKind::NativeVecU8 | JitKind::NativeVecNarrow(_))
            )
    })
}

/// How parameter `pidx` of `body` crosses the boundary: its type's kind,
/// except that bytes taken by value that the body only reads are lent as a
/// byte view, which copies nothing, since a body that never writes or grows
/// them cannot reach the caller's bytes through it.
fn param_kind(
    body: &Body,
    tcx: &TyCtxt,
    pidx: u32,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> Option<JitKind> {
    let local = gossamer_mir::Local(pidx);
    let ty = body.local_ty(local);
    let kind = ty_to_kind(tcx, ty, enum_shapes, struct_shapes)?;
    // A by-value slice parameter is typed as a shared reference to it.
    let held = match tcx.kind_of(ty) {
        TyKind::Ref {
            mutability: gossamer_types::Mutbl::Not,
            inner,
        } => *inner,
        _ => ty,
    };
    let byte_slice = matches!(tcx.kind_of(held), TyKind::Slice(elem) | TyKind::Vec(elem)
        if matches!(tcx.kind_of(*elem), TyKind::Int(gossamer_types::IntTy::U8)));
    if matches!(kind, JitKind::NativeVecU8) && byte_slice && param_only_read(body, local) {
        return Some(JitKind::BytesView);
    }
    Some(kind)
}

/// Whether every mention of `local` in `body` reads it: its length, or an
/// element through the runtime's element reads or an index projection.
fn param_only_read(body: &Body, local: gossamer_mir::Local) -> bool {
    use gossamer_mir::{ConstValue, Operand, Rvalue, StatementKind, Terminator};
    let reads = |name: &str| name == "gos_rt_len" || name.starts_with("gos_rt_vec_get");
    let mentions_whole = |op: &Operand| matches!(op, Operand::Copy(place) if place.local == local && place.projection.is_empty());
    let read_call = |name: &str, args: &[Operand]| {
        reads(name) && args.iter().skip(1).all(|op| !mentions_whole(op))
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign { place, rvalue } => {
                    if place.local == local {
                        return false;
                    }
                    let ok = match rvalue {
                        Rvalue::CallIntrinsic { name, args } => {
                            read_call(name, args) || !args.iter().any(mentions_whole)
                        }
                        Rvalue::Len(_) | Rvalue::StaticLoad(_) => true,
                        Rvalue::Ref { place, .. } => place.local != local,
                        Rvalue::Use(op)
                        | Rvalue::UnaryOp { operand: op, .. }
                        | Rvalue::Cast { operand: op, .. }
                        | Rvalue::Repeat { value: op, .. } => !mentions_whole(op),
                        Rvalue::BinaryOp { lhs, rhs, .. } => {
                            !mentions_whole(lhs) && !mentions_whole(rhs)
                        }
                        Rvalue::Aggregate { operands, .. } => !operands.iter().any(mentions_whole),
                    };
                    if !ok {
                        return false;
                    }
                }
                StatementKind::Nop
                | StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_) => {}
                _ => {
                    if gossamer_mir::statement_locals(stmt).contains(&local) {
                        return false;
                    }
                }
            }
        }
        match &block.terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                if destination.local == local {
                    return false;
                }
                let named_read = matches!(callee, Operand::Const(ConstValue::Str(name))
                    if read_call(name, args));
                if !named_read && args.iter().any(mentions_whole) {
                    return false;
                }
            }
            Terminator::Drop { place, .. } if place.local == local => return false,
            _ => {}
        }
    }
    true
}

/// Returns `true` when `body` uses a construct the JIT lowers incorrectly,
/// so the VM must keep it on the bytecode interpreter:
///
/// - A `&mut` parameter over a sequence whose elements the trampoline cannot
///   build and read back (`Vec<String>`, `Vec<Vec<i64>>`, a `HashMap`).
/// - A goroutine-spawn site or a cross-goroutine sync primitive
///   (channel / `WaitGroup` / Mutex / ... - see
///   [`is_cross_goroutine_rt`]). Under `gos` the spawned side runs
///   on the VM scheduler against the interpreter's own handle
///   registries; a native body would mint and wait on the *runtime*
///   registries instead, so the two sides never observe each other
///   (a `wg.wait()` deadlock). Such bodies stay on bytecode.
#[allow(
    clippy::too_many_lines,
    reason = "keeping every native-admission safety check in one audit point is deliberate"
)]
fn body_jit_unsupported(body: &Body, tcx: &TyCtxt) -> bool {
    use gossamer_mir::{ConstValue, Operand, Rvalue, StatementKind, Terminator};
    use gossamer_types::Mutbl;

    if calls_vm_binding(body, &crate::native_symbols::lazy_binding_symbol_names()) {
        if std::env::var("GOS_JIT_TRACE").is_ok() {
            eprintln!(
                "jit: unsupported {} calls a calling-back binding",
                body.name
            );
        }
        return true;
    }

    if body_has_oversized_fixed_aggregate(body, tcx) {
        if std::env::var("GOS_JIT_TRACE").is_ok() {
            eprintln!("jit: unsupported {} oversized fixed aggregate", body.name);
        }
        return true;
    }
    for idx in 0..body.locals.len() {
        let lty =
            tcx.kind_of(body.local_ty(gossamer_mir::Local(u32::try_from(idx).unwrap_or(u32::MAX))));
        if jit_local_ty_needs_bytecode(
            tcx,
            body.local_ty(gossamer_mir::Local(u32::try_from(idx).unwrap_or(u32::MAX))),
        ) {
            if std::env::var("GOS_JIT_TRACE").is_ok() {
                eprintln!(
                    "jit: unsupported {} local#{idx} bytecode-only {}",
                    body.name,
                    describe_jit_local_ty(tcx, lty)
                );
            }
            return true;
        }
        // A `Vec`/`[T]` whose element is a payload-bearing enum is safe to
        // read, but handing one back needs native-to-VM element ownership
        // transfer. Keep that shape on bytecode until its lift path can retain
        // every vector element before the native aggregate is released. What
        // matters is the value that crosses back, so a body that only reads
        // such a vector - a serializer, a derived `fmt` - is admitted.
        if let TyKind::Vec(elem) | TyKind::Slice(elem) = lty
            && tcx.is_payload_enum(*elem)
            && ty_carries_payload_enum_vec(tcx, body.local_ty(gossamer_mir::Local::RETURN))
        {
            if std::env::var("GOS_JIT_TRACE").is_ok() {
                eprintln!(
                    "jit: unsupported {} local#{idx} payload-enum vec return kind={lty:?}",
                    body.name
                );
            }
            return true;
        }
    }
    // A `&mut` sequence parameter crosses as the vector handle itself, which
    // the body mutates in place; the trampoline builds that vector from the
    // caller's binding and reads it back afterwards. Only the element layouts
    // it can build and read back are admitted: a vector of `String`s or of
    // vectors owns its elements, and a `HashMap` has no native marshalling.
    for pidx in 1..=body.arity {
        let TyKind::Ref {
            mutability: Mutbl::Mut,
            inner,
        } = tcx.kind_of(body.local_ty(gossamer_mir::Local(pidx)))
        else {
            continue;
        };
        let written_back = match tcx.kind_of(*inner) {
            TyKind::Vec(_) | TyKind::Slice(_) => matches!(
                ty_to_kind(tcx, *inner, &HashMap::new(), &HashMap::new()),
                Some(
                    JitKind::NativeVecI64
                        | JitKind::NativeVecF64
                        | JitKind::NativeVecTupleIF
                        | JitKind::NativeVecStruct(_)
                        | JitKind::NativeVecU8
                        | JitKind::NativeVecNarrow(_)
                )
            ),
            TyKind::HashMap { .. } => false,
            _ => true,
        };
        if !written_back {
            if std::env::var("GOS_JIT_TRACE").is_ok() {
                eprintln!(
                    "jit: unsupported {} param#{pidx} mutable aggregate ref",
                    body.name
                );
            }
            return true;
        }
    }
    if body_has_cross_goroutine_ops(body) {
        if std::env::var("GOS_JIT_TRACE").is_ok() {
            eprintln!("jit: unsupported {} cross-goroutine op", body.name);
        }
        return true;
    }
    let has_fn_arg = |args: &[Operand]| args.iter().any(|a| matches!(a, Operand::FnRef { .. }));
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &stmt.kind
            {
                if *name == "gos_jit_unsupported_user_iterator" || has_fn_arg(args) {
                    return true;
                }
            }
        }
        if let Terminator::Call { callee, args, .. } = &block.terminator {
            if has_fn_arg(args) {
                if std::env::var("GOS_JIT_TRACE").is_ok() {
                    eprintln!("jit: unsupported {} function argument call", body.name);
                }
                return true;
            }
            // Appending into a `&mut String` PARAMETER writes through a
            // reference the caller still holds, so the runtime cannot take
            // the accumulator's buffer and each append copies the prefix -
            // linear work per step, quadratic over a builder loop. An
            // accumulator that is the body's own local has no second holder
            // and grows in place, which is what the self-consuming append
            // lowering builds.
            if matches!(callee, Operand::Const(ConstValue::Str(name)) if name == "gos_rt_str_append_bytes")
                && append_target_is_mut_ref_param(body, tcx, args)
            {
                if std::env::var("GOS_JIT_TRACE").is_ok() {
                    eprintln!(
                        "jit: unsupported {} string append into a &mut param",
                        body.name
                    );
                }
                return true;
            }
        }
    }
    false
}

/// Whether `body` calls a binding item that is not among the wire `symbols`
/// native code can call: an item that calls Gossamer callables back runs on
/// the VM, which native code cannot call into, so its caller stays there too.
fn calls_vm_binding(body: &Body, symbols: &[&str]) -> bool {
    use gossamer_mir::{ConstValue, Operand, Terminator};
    body.blocks.iter().any(|block| {
        matches!(
            &block.terminator,
            Terminator::Call { callee: Operand::Const(ConstValue::Str(name)), .. }
                if name.starts_with("gos_binding_") && !symbols.contains(&name.as_str())
        )
    })
}

/// Whether a `gos_rt_str_append_bytes` call writes into a `&mut String`
/// parameter rather than into a local the body owns outright.
fn append_target_is_mut_ref_param(
    body: &Body,
    tcx: &TyCtxt,
    args: &[gossamer_mir::Operand],
) -> bool {
    use gossamer_mir::Operand;
    let Some(target) = args.first() else {
        return false;
    };
    let local = match target {
        Operand::Copy(place) => place.local,
        _ => return false,
    };
    if local.0 == 0 || body.arity < local.0 {
        return false;
    }
    matches!(
        tcx.kind_of(body.local_ty(local)),
        TyKind::Ref {
            mutability: gossamer_types::Mutbl::Mut,
            ..
        }
    )
}

const JIT_MAX_FIXED_AGGREGATE_SLOTS: u64 = (64 * 1024) / 8;

fn body_has_oversized_fixed_aggregate(body: &Body, tcx: &TyCtxt) -> bool {
    body.locals.iter().any(|local| {
        fixed_aggregate_slots(tcx, local.ty, &mut std::collections::HashSet::new())
            .is_some_and(|slots| slots > JIT_MAX_FIXED_AGGREGATE_SLOTS)
    })
}

fn fixed_aggregate_slots(
    tcx: &TyCtxt,
    ty: Ty,
    visiting: &mut std::collections::HashSet<Ty>,
) -> Option<u64> {
    let ty = match tcx.kind_of(ty) {
        TyKind::Ref { inner, .. } => *inner,
        _ => ty,
    };
    match tcx.kind_of(ty) {
        TyKind::Bool
        | TyKind::Char
        | TyKind::Int(_)
        | TyKind::Float(_)
        | TyKind::String
        | TyKind::Duration
        | TyKind::Instant => Some(1),
        TyKind::Array {
            elem,
            len: ArrayLen::Concrete(len),
        } => fixed_aggregate_slots(tcx, *elem, visiting)
            .map(|elem_slots| (*len as u64).saturating_mul(elem_slots)),
        TyKind::Tuple(_) if let Some(layout) = tcx.packed_layout(ty) => {
            Some(u64::from(layout.size / 8))
        }
        TyKind::Tuple(elems) => {
            let mut total = 0u64;
            for elem in elems {
                total = total.saturating_add(fixed_aggregate_slots(tcx, *elem, visiting)?);
            }
            Some(total)
        }
        TyKind::Adt { def, substs } => {
            if !visiting.insert(ty) {
                return Some(1);
            }
            if let Some(layout) = tcx.packed_layout(ty) {
                return Some(u64::from(layout.size / 8));
            }
            let fields = tcx.adt_field_tys(*def, substs)?;
            let mut total = 0u64;
            for field in fields {
                total = total.saturating_add(fixed_aggregate_slots(tcx, *field, visiting)?);
            }
            Some(total.max(1))
        }
        _ => Some(1),
    }
}

fn jit_local_ty_needs_bytecode(tcx: &TyCtxt, ty: Ty) -> bool {
    jit_local_ty_needs_bytecode_inner(tcx, ty, &mut std::collections::HashSet::new())
}

/// True when a map key or value of this type is stored directly by the typed
/// `gos_rt_map_*` entry points, so a native body owns the entry outright.
/// Anything else - a struct, an enum, a nested container - is stored as an
/// owned blob or an RC child whose lifetime the VM manages per entry.
fn jit_map_component_ok(tcx: &TyCtxt, ty: Ty) -> bool {
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    matches!(
        tcx.kind_of(ty),
        TyKind::Int(_) | TyKind::Bool | TyKind::Char | TyKind::Float(_) | TyKind::String
    )
}

/// True when a map key of this type reaches the content-hashing `skey`
/// runtime, which folds the key's flat slot block through the per-slot
/// descriptor the MIR emits alongside the call.
///
/// Mirrors the descriptor the MIR builds for an aggregate key: a tuple,
/// fixed array, or plain struct whose leaf slots are scalars or `String`.
/// A key shape the descriptor cannot spell keeps the whole body on
/// bytecode, because there is no `skey` call for it to lower to.
fn jit_map_key_descriptor_ok(tcx: &TyCtxt, ty: Ty, depth: u32) -> bool {
    if depth > 8 {
        return false;
    }
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    match tcx.kind_of(ty) {
        TyKind::Int(_) | TyKind::Bool | TyKind::Char | TyKind::Float(_) | TyKind::String => true,
        TyKind::Tuple(elems) => {
            !elems.is_empty()
                && elems
                    .iter()
                    .all(|elem| jit_map_key_descriptor_ok(tcx, *elem, depth + 1))
        }
        TyKind::Array { elem, len } => {
            matches!(len, gossamer_types::ArrayLen::Concrete(n) if *n > 0)
                && jit_map_key_descriptor_ok(tcx, *elem, depth + 1)
        }
        // A plain struct inlines its fields into the same slot block. An
        // enum varies its layout per variant and keys through the separate
        // `ekey` descriptor instead, handled by [`jit_map_enum_key_ok`].
        TyKind::Adt { def, substs } if def.local < u32::MAX - 64 => {
            (tcx.enum_variant_tys(*def).is_none() || tcx.is_flat_enum_def(def.local))
                && tcx.adt_field_tys(*def, substs).is_some_and(|fields| {
                    !fields.is_empty()
                        && fields
                            .iter()
                            .all(|field| jit_map_key_descriptor_ok(tcx, *field, depth + 1))
                })
        }
        _ => false,
    }
}

/// True when a map key of this enum type reaches the `ekey` runtime, which
/// hashes by discriminant and payload through the structural-equality
/// descriptor the MIR interns for the type.
///
/// The descriptor's presence is the authority: the MIR registers it exactly
/// when it routes the type's map operations to `ekey`, and declines both
/// together for a variant shape it cannot classify. An enum whose payloads
/// need their types to order keys through `skey` instead. An enum without one keys
/// by node address, which no native entry point reproduces.
fn jit_map_enum_key_ok(tcx: &TyCtxt, ty: Ty) -> bool {
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    matches!(tcx.kind_of(ty), TyKind::Adt { def, .. } if tcx.enum_variant_tys(*def).is_some())
        && !tcx.enum_payload_words_need_types(ty)
        && tcx
            .rc_meta(&format!("gos_rc_meta_enumeq_{}", ty.as_u32()))
            .is_some()
}

fn jit_local_ty_needs_bytecode_inner(
    tcx: &TyCtxt,
    ty: Ty,
    visiting: &mut std::collections::HashSet<Ty>,
) -> bool {
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        if matches!(tcx.kind_of(*inner), TyKind::Adt { def, .. } if def.local == u32::MAX)
            || matches!(tcx.kind_of(*inner), TyKind::Adt { def, .. } if def.local == u32::MAX - 1)
                && !jit_option_locals_ok()
        {
            return true;
        }
        ty = *inner;
    }
    if !visiting.insert(ty) {
        return false;
    }
    match tcx.kind_of(ty) {
        TyKind::Bool
        | TyKind::Char
        | TyKind::Int(_)
        | TyKind::Float(_)
        | TyKind::Unit
        | TyKind::Never
        | TyKind::String
        | TyKind::Duration
        | TyKind::Instant
        // A dynamic value is the same one-word handle on both tiers, and
        // every operation on it lowers to the `gos_rt_dyn_*` call the AOT
        // backend emits.
        | TyKind::DynValue => false,
        TyKind::Vec(elem)
        | TyKind::Slice(elem)
        | TyKind::Array { elem, .. }
        | TyKind::Simd { elem, .. } => jit_local_ty_needs_bytecode_inner(tcx, *elem, visiting),
        // Erased before lowering; a leak takes its representation's answer.
        TyKind::Nominal { repr, .. } => jit_local_ty_needs_bytecode_inner(tcx, *repr, visiting),
        TyKind::Tuple(elems) => elems
            .iter()
            .any(|elem| jit_local_ty_needs_bytecode_inner(tcx, *elem, visiting)),
        TyKind::Adt { def, .. } if def.local == u32::MAX - 1 => !jit_option_locals_ok(),
        TyKind::Adt { def, substs } if def.local == u32::MAX => {
            substs.types().into_iter().any(|payload| {
                !matches!(tcx.kind_of(payload), TyKind::DynError)
                    && jit_local_ty_needs_bytecode_inner(tcx, payload, visiting)
            })
        }
        TyKind::Adt { def, .. } if def.local == u32::MAX - 20 => false,
        // A `sync` atomic is the runtime's cell on both tiers: the VM holds a
        // share of the same `GosAtomicI64` a native body updates.
        TyKind::Adt { def, .. } if (u32::MAX - 57..=u32::MAX - 54).contains(&def.local) => false,
        // A `sync::Mutex` is the runtime's lock on both tiers: the VM value
        // holds a share of the `GosMutex` a native body locks, and the lock
        // counts a VM thread's wait toward the VM's deadlock check.
        TyKind::Adt { def, .. } if def.local == u32::MAX - 50 => false,
        // A `Frozen` value, and a drop type's record box, is a counted node
        // whose fields a native body reads through a reference to its record,
        // as the AOT backend does.
        TyKind::Adt { def, .. } if def.local == FROZEN_DEF_LOCAL => false,
        // A `runtime::Guard` a body makes is the runtime's counted guard, whose
        // cleanup runs at the body's cleanup points, as in the AOT backend.
        TyKind::Adt { def, .. } if def.local == u32::MAX - 49 => false,
        // A runtime container's handle is the same one word on both tiers,
        // and every operation on it lowers to the `gos_rt_*` call the AOT
        // backend emits, so a body that builds and consumes one internally
        // needs no bytecode representation for it. The boundary is decided
        // separately by `ty_to_kind`.
        TyKind::Adt { def, .. } if is_bare_container_handle(def.local) => false,
        // A callable value is one machine word: either a raw code address
        // (`FnDef`) or an env pointer whose first word is the code address
        // (`FnPtr` / `FnTrait` / `Closure`, post the MIR's coercion). The
        // combinator surface built on them renders and reads every element
        // class the same way the bytecode tier does, so a body holding one
        // compiles; only a signature mentioning a type with no native
        // representation keeps it back.
        TyKind::FnDef { .. } => false,
        TyKind::FnPtr(sig) | TyKind::FnTrait(sig) => {
            let sig = sig.clone();
            sig.inputs
                .iter()
                .chain(std::iter::once(&sig.output))
                .any(|ty| jit_local_ty_needs_bytecode_inner(tcx, *ty, visiting))
        }
        TyKind::Closure { .. } => false,
        TyKind::Adt { def, substs } if def.local < u32::MAX - 64 => {
            let struct_unsafe = tcx.adt_field_tys(*def, substs).is_some_and(|fields| {
                fields
                    .iter()
                    .any(|field| jit_local_ty_needs_bytecode_inner(tcx, *field, visiting))
            });
            let enum_unsafe = tcx.enum_variant_tys(*def).is_some_and(|variants| {
                variants
                    .iter()
                    .flatten()
                    .any(|field| jit_local_ty_needs_bytecode_inner(tcx, *field, visiting))
            });
            struct_unsafe || enum_unsafe
        }
        // A map local is the runtime `GosMap` pointer the compiled tiers
        // already use, and every operation on it lowers to the same
        // `gos_rt_map_*` call the AOT backend emits, so a body that builds and
        // consumes a map internally needs no conversion. A map in a parameter
        // or return position is a different question - the VM holds its own
        // representation there - and `ty_to_kind` declines those separately.
        //
        // Only the storage shapes the typed map helpers understand qualify. A
        // map whose value is a struct or carries heap children needs the
        // per-entry ownership the VM applies when it hands a value back, which
        // the native entry points do not reproduce.
        //
        // A content-hashed key is one the `skey` / `ekey` runtimes fold
        // through the descriptor the MIR passes with every call, so a tuple,
        // fixed array, plain struct, or descriptor-bearing enum key stays
        // native alongside the scalar and `String` fast paths.
        TyKind::HashMap { key, value, .. } => {
            !(jit_map_component_ok(tcx, *key)
                || jit_map_key_descriptor_ok(tcx, *key, 0)
                || jit_map_enum_key_ok(tcx, *key))
                || (!jit_map_component_ok(tcx, *value)
                    && jit_local_ty_needs_bytecode_inner(tcx, *value, visiting))
        }
        // An `errors::Error` is a `*mut GosError` handle the runtime owns, the
        // same one word the LLVM tier lowers with no special casing, so a
        // local that never crosses the boundary needs no bytecode
        // representation. The boundary itself is decided by `ty_to_kind`.
        TyKind::DynError => false,
        // Options, other tagged standard-library carriers, and opaque handles
        // still need the bytecode path. Ordinary user aggregates are safe as
        // internal native locals and are checked recursively above.
        // A lazy iterator is one word either way, but not the SAME word: the
        // runtime's `gos_rt_lazy_iter_*` hands back a pointer where the
        // bytecode tier keeps a registry index under the identical type.
        // Nothing in the type tells them apart, so the local is admitted only
        // where the body itself built it - `body_builds_every_iterator_local`
        // proves that before this check is consulted.
        TyKind::Iterator(elem) => jit_local_ty_needs_bytecode_inner(tcx, *elem, visiting),
        // A `json::Value` is one word natively, the runtime's document
        // handle, and the bytecode tier holds the same type as its own
        // counted value. No boundary kind, struct shape, or enum shape
        // carries one, so a compiled body only ever holds the handle compiled
        // code made, and every operation on it lowers to the `gos_rt_json_*`
        // call the AOT backend emits.
        TyKind::JsonValue => false,
        TyKind::Adt { .. }
        | TyKind::Range(_)
        | TyKind::Sender(_)
        | TyKind::Receiver(_)
        | TyKind::JoinHandle(_)
        | TyKind::Alias { .. }
        | TyKind::Dyn(_)
        | TyKind::Error => true,
        TyKind::Var(_) | TyKind::Param { .. } | TyKind::Projection { .. } => false,
        TyKind::Ref { .. } => unreachable!("reference layers are peeled above"),
    }
}

fn describe_jit_local_ty(tcx: &TyCtxt, kind: &TyKind) -> String {
    match kind {
        TyKind::Vec(elem) | TyKind::Slice(elem) => {
            format!("{kind:?} elem={:?}", tcx.kind_of(*elem))
        }
        TyKind::Array { elem, .. } => {
            format!("{kind:?} elem={:?}", tcx.kind_of(*elem))
        }
        TyKind::Adt { substs, .. } => {
            let payloads: Vec<&TyKind> = substs
                .types()
                .into_iter()
                .map(|ty| tcx.kind_of(ty))
                .collect();
            format!("{kind:?} payloads={payloads:?}")
        }
        _ => format!("{kind:?}"),
    }
}

/// `true` when `body` spawns a goroutine or touches a cross-goroutine
/// sync primitive (see [`is_cross_goroutine_rt`]). Checked per body in
/// [`body_jit_unsupported`] and transitively in [`jit_compile_set`]:
/// native callers of such a body would reach the runtime's registries
/// through the native call, so the whole chain stays on bytecode.
fn body_has_cross_goroutine_ops(body: &Body) -> bool {
    use gossamer_mir::{ConstValue, Operand, Rvalue, StatementKind, Terminator};
    body.blocks.iter().any(|block| {
        let stmt_hit = block.stmts.iter().any(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, .. },
                    ..
                } if is_cross_goroutine_rt(name)
            )
        });
        stmt_hit
            || matches!(
                &block.terminator,
                Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(name)),
                    ..
                } if is_cross_goroutine_rt(name)
            )
    })
}

/// Runtime shims whose VM twins live in the interpreter's own handle
/// registries (builtins.rs), not in `gossamer-runtime`'s. A JIT'd body
/// calling one would operate on native-registry handles that VM-side
/// goroutines can never resolve, so any body referencing this family -
/// a `go` spawn, a channel op, or a sync-handle mint / use - must stay
/// on the bytecode path where every participant shares one registry.
fn is_cross_goroutine_rt(name: &str) -> bool {
    const FAMILIES: &[&str] = &[
        "gos_rt_spawn",
        // Every cohort shim, `gos_rt_cohorts` (the live-cohort listing)
        // included: the VM's cohorts are in its own registry.
        "gos_rt_cohort",
        "gos_rt_join",
        "gos_rt_chan_",
        "gos_rt_wg_",
        "gos_rt_rwlock_",
        "gos_rt_once_",
        "gos_rt_barrier_",
        "gos_rt_sync_",
    ];
    // A `Mutex` and a `MutexCell` are the runtime's own handles, the same to
    // native code and the VM, so their shims are not in the list.
    FAMILIES.iter().any(|prefix| name.starts_with(prefix))
}

/// Interprocedural fixpoint computing, per JIT-compiled body, whether its
/// return value provably originates from a fresh allocation (a constructor
/// or a call to another fresh body) rather than a passthrough / projection
/// of an enum parameter. Sound and conservative: any value that might alias
/// an enum input is "tainted", and a body is fresh only when its return
/// local is never tainted. See [`JitFn::returns_fresh`].
// One cohesive interprocedural dataflow fixpoint; the taint helpers and the
// inner/outer iteration read together, so splitting it would obscure the
// analysis rather than clarify it.
#[allow(clippy::too_many_lines)]
fn compute_returns_fresh(bodies: &[Body], tcx: &TyCtxt) -> HashMap<String, bool> {
    use gossamer_mir::{Local, Operand, Rvalue, StatementKind, Terminator};
    use gossamer_types::TyKind;
    use std::collections::HashSet;

    let is_enum_ref = |body: &Body, l: Local| -> bool {
        let mut ty = body.local_ty(l);
        while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
            ty = *inner;
        }
        tcx.is_rc_managed(ty)
    };
    // An operand may alias an enum input: a tainted local, or any place
    // reached through a projection (an enum-child read).
    let op_alias = |op: &Operand, tainted: &HashSet<u32>| -> bool {
        matches!(op, Operand::Copy(p) if !p.projection.is_empty() || tainted.contains(&p.local.0))
    };
    // Whether an rvalue produces (or stores) a value that may alias an enum
    // input. Enum construction lowers to intrinsics, not `Aggregate`:
    // `gos_rc_alloc*` is a FRESH node; `gos_enum_load` reads a child of its
    // base and `gos_enum_tag` / `gos_enum_set_disc` return the node, so both
    // carry their base operand's taint; other intrinsics / rvalues are
    // conservatively treated as aliasing.
    let rvalue_alias = |rvalue: &Rvalue, tainted: &HashSet<u32>| -> bool {
        match rvalue {
            Rvalue::Use(op) => op_alias(op, tainted),
            Rvalue::Aggregate { operands, .. } => operands.iter().any(|op| op_alias(op, tainted)),
            Rvalue::CallIntrinsic { name, args } => {
                if name.starts_with("gos_rc_alloc") {
                    false
                } else if *name == "gos_enum_load"
                    || *name == "gos_enum_slot_ptr"
                    || *name == "gos_enum_word_addr"
                    || name.starts_with("gos_enum_tag")
                    || name.starts_with("gos_enum_set_disc")
                    || name.starts_with("gos_enum_disc_tag")
                {
                    args.first().is_some_and(|op| op_alias(op, tainted))
                } else {
                    true
                }
            }
            _ => true,
        }
    };

    let def_to_name: HashMap<_, &str> = bodies
        .iter()
        .filter_map(|b| b.def.map(|d| (d, b.name.as_str())))
        .collect();
    let mut fresh: HashMap<String, bool> = bodies.iter().map(|b| (b.name.clone(), true)).collect();
    loop {
        let mut outer_changed = false;
        for body in bodies {
            let mut tainted: HashSet<u32> = HashSet::new();
            for p in 1..=body.arity {
                if is_enum_ref(body, Local(p)) {
                    tainted.insert(p);
                }
            }
            loop {
                let mut changed = false;
                for block in &body.blocks {
                    for stmt in &block.stmts {
                        let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                            continue;
                        };
                        // Taint the assignment's root local: for a bare target
                        // that is the produced value; for a field-projection
                        // target (`node.field = child`) the node co-owns a
                        // stored aliasing child, so it is tainted too.
                        let root = place.local;
                        if !is_enum_ref(body, root)
                            || tainted.contains(&root.0)
                            || !rvalue_alias(rvalue, &tainted)
                        {
                            continue;
                        }
                        tainted.insert(root.0);
                        changed = true;
                    }
                    if let Terminator::Call {
                        callee,
                        destination,
                        ..
                    } = &block.terminator
                        && destination.is_simple()
                        && is_enum_ref(body, destination.local)
                        && !tainted.contains(&destination.local.0)
                    {
                        let callee_fresh = match callee {
                            Operand::FnRef { def, substs } if substs.is_empty() => def_to_name
                                .get(def)
                                .and_then(|n| fresh.get(*n))
                                .copied()
                                .unwrap_or(false),
                            _ => false,
                        };
                        if !callee_fresh {
                            tainted.insert(destination.local.0);
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
            let ret_fresh = !is_enum_ref(body, Local(0)) || !tainted.contains(&0);
            if fresh[&body.name] && !ret_fresh {
                fresh.insert(body.name.clone(), false);
                outer_changed = true;
            }
        }
        if !outer_changed {
            break;
        }
    }
    fresh
}

fn body_kinds(
    body: &Body,
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> Option<(Vec<JitKind>, JitKind)> {
    classify_body_kinds(body, tcx, enum_shapes, struct_shapes).ok()
}

/// The boundary kinds of `body`'s parameters and return, or the slot that has
/// none, named with its type for `GOS_JIT_TRACE`.
fn classify_body_kinds(
    body: &Body,
    tcx: &TyCtxt,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> std::result::Result<(Vec<JitKind>, JitKind), String> {
    let render = |ty: Ty| gossamer_types::printer::render_ty(tcx, ty);
    let mut params = Vec::with_capacity(body.arity as usize);
    for pidx in 1..=body.arity {
        let local = gossamer_mir::Local(pidx);
        let ty = body.local_ty(local);
        let Some(kind) = param_kind(body, tcx, pidx, enum_shapes, struct_shapes) else {
            return Err(format!(
                "param {pidx} `{}` has no boundary kind",
                render(ty)
            ));
        };
        // A lazy iterator is a runtime handle when compiled code built it and
        // a bytecode registry index when the VM did. The two are
        // indistinguishable in a parameter, so a body that takes one stays on
        // bytecode, where both spellings mean the same thing.
        if matches!(tcx.kind_of(ty), TyKind::Iterator(_)) {
            return Err(format!("param {pidx} `{}` is a lazy iterator", render(ty)));
        }
        // A `Vec<String>` the trampoline built is freed - strings and all -
        // after the call, so it may only be lent to the body. Taken by value
        // the body owns its elements and may consume them, and the free would
        // then read storage the body already released.
        if matches!(kind, JitKind::NativeVecStr) && !matches!(tcx.kind_of(ty), TyKind::Ref { .. }) {
            return Err(format!(
                "param {pidx} `{}` takes strings by value",
                render(ty)
            ));
        }
        // `Result<Enum, errors::Error>` and `TupleReturn` are return-only
        // marshalling shapes; the trampoline has no inbound path for them.
        if matches!(kind, JitKind::ResultEnumPtr(_) | JitKind::TupleReturn(_)) {
            return Err(format!(
                "param {pidx} `{}` is a return-only shape",
                render(ty)
            ));
        }
        params.push(kind);
    }
    if param_carrier_box_metas(body, tcx, &params).is_none() {
        return Err("a carrier parameter has no box layout".to_string());
    }
    let ret = body.local_ty(gossamer_mir::Local::RETURN);
    if matches!(tcx.kind_of(ret), TyKind::Iterator(_)) {
        return Err(format!("return `{}` is a lazy iterator", render(ret)));
    }
    let Some(returns) = ty_to_kind(tcx, ret, enum_shapes, struct_shapes) else {
        return Err(format!("return `{}` has no boundary kind", render(ret)));
    };
    // A flat array block is an inbound marshalling shape only: a returned
    // one would have to outlive the body with no owner to free it. A
    // borrowed scalar is lent for the call and has nothing to return. A box
    // the body answers is the compiled program's own, which no VM box holds.
    if matches!(
        returns,
        JitKind::ArrayBlockPtr(..)
            | JitKind::ScalarRef
            | JitKind::FrozenBox { .. }
            | JitKind::DropValue(_)
    ) {
        return Err(format!(
            "return `{}` is a parameter-only shape",
            render(ret)
        ));
    }
    Ok((params, returns))
}

/// The slot encoding for a fixed array's element, or `None` when the
/// element is not one the flat block can carry.
///
/// Only an element the compiled tier strides a full 8-byte slot for
/// belongs here: the block hands the body one slot per element, so an
/// element it addresses at a narrower stride would read and write the
/// wrong bytes. `bool` packs to a single byte and is excluded for that
/// reason, as is every narrower integer.
fn array_elem_class(tcx: &TyCtxt, elem: Ty) -> Option<ArrayElem> {
    match tcx.kind_of(elem) {
        TyKind::Int(gossamer_types::IntTy::I64) => Some(ArrayElem::I64),
        TyKind::Float(gossamer_types::FloatTy::F64) => Some(ArrayElem::F64),
        TyKind::Char => Some(ArrayElem::Char),
        _ => None,
    }
}

/// True when `ty` is the 2-tuple `(i64, f64)` - the element shape the
/// trampoline marshals as a 16-byte primitive `GosVec` slot.
fn is_i64_f64_tuple(tcx: &TyCtxt, ty: Ty) -> bool {
    if let TyKind::Tuple(elems) = tcx.kind_of(ty) {
        elems.len() == 2
            && matches!(
                tcx.kind_of(elems[0]),
                TyKind::Int(gossamer_types::IntTy::I64)
            )
            && matches!(
                tcx.kind_of(elems[1]),
                TyKind::Float(gossamer_types::FloatTy::F64)
            )
    } else {
        false
    }
}

/// True when `ty` is `Vec<i64>` / `[i64]` - the inner element shape of a
/// `Vec<Vec<i64>>` the trampoline marshals as a nested `GosVec`.
fn is_i64_vec(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(
        tcx.kind_of(ty),
        TyKind::Vec(inner) | TyKind::Slice(inner)
            if matches!(tcx.kind_of(*inner), TyKind::Int(gossamer_types::IntTy::I64))
    )
}

/// Reports the peeled shape `ty_to_kind` is about to classify, under
/// `GOS_TYDUMP`.
fn trace_ty_to_kind(tcx: &TyCtxt, ty: Ty) {
    if std::env::var("GOS_TYDUMP").is_err() {
        return;
    }
    let inner = match tcx.kind_of(ty) {
        TyKind::Vec(e) | TyKind::Slice(e) => Some(tcx.kind_of(*e).clone()),
        _ => None,
    };
    let is_i64_vec_of_elem = match tcx.kind_of(ty) {
        TyKind::Vec(e) | TyKind::Slice(e) => is_i64_vec(tcx, *e),
        _ => false,
    };
    eprintln!(
        "TYDUMP ty_to_kind peeled kind = {:?} inner = {inner:?} is_i64_vec_of_elem = {is_i64_vec_of_elem:?}",
        tcx.kind_of(ty),
    );
}

/// The payload tree of the `Option` / `Result` `ty`, or `None` when an arm
/// holds a payload with no one-word encoding the trampoline reads.
fn carrier_shape(
    tcx: &TyCtxt,
    ty: Ty,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> Option<CarrierShape> {
    let mut nodes = Vec::new();
    let mut shapes = CarrierLayouts {
        enum_shapes,
        struct_shapes,
        enum_shape: None,
        struct_shape: None,
    };
    push_carrier_nodes(tcx, ty, &mut shapes, &mut nodes)?;
    let mut shape = CarrierShape::from_nodes(&nodes)?;
    if let Some(index) = shapes.enum_shape {
        shape = shape.with_enum_shape(index);
    }
    if let Some(index) = shapes.struct_shape {
        shape = shape.with_struct_shape(index);
    }
    Some(shape)
}

/// The shape tables a carrier tree's payloads are classified against, and the
/// one enum shape and one struct shape the tree may name.
struct CarrierLayouts<'a> {
    enum_shapes: &'a HashMap<u32, u32>,
    struct_shapes: &'a HashMap<Ty, u32>,
    enum_shape: Option<u32>,
    struct_shape: Option<u32>,
}

/// Appends the preorder nodes of `ty`. Every heap-enum payload of one shape
/// must be the same enum, and every struct payload the same struct, as the
/// shape names a single layout of each.
fn push_carrier_nodes(
    tcx: &TyCtxt,
    ty: Ty,
    shapes: &mut CarrierLayouts<'_>,
    nodes: &mut Vec<CarrierNode>,
) -> Option<()> {
    if nodes.len() >= CarrierShape::MAX_NODES {
        return None;
    }
    let node = match tcx.kind_of(ty) {
        TyKind::Adt { def, substs } if def.local == u32::MAX - 1 => {
            nodes.push(CarrierNode::Option);
            return push_carrier_nodes(tcx, *substs.types().first()?, shapes, nodes);
        }
        TyKind::Adt { def, substs } if def.local == u32::MAX => {
            let arms = substs.types();
            nodes.push(CarrierNode::Result);
            push_carrier_nodes(tcx, *arms.first()?, shapes, nodes)?;
            return push_carrier_nodes(tcx, *arms.get(1)?, shapes, nodes);
        }
        TyKind::Adt { def, .. } if tcx.is_rc_managed(ty) => {
            let index = *shapes.enum_shapes.get(&def.local)?;
            if shapes
                .enum_shape
                .replace(index)
                .is_some_and(|seen| seen != index)
            {
                return None;
            }
            CarrierNode::Enum
        }
        // A struct of scalars wider than a slot rides in a copy blob of its
        // own slots.
        TyKind::Adt { .. } if is_scalar_struct(tcx, ty) && tcx.slot_bytes(ty) > 8 => {
            let index = *shapes.struct_shapes.get(&ty)?;
            if shapes
                .struct_shape
                .replace(index)
                .is_some_and(|seen| seen != index)
            {
                return None;
            }
            CarrierNode::Struct
        }
        TyKind::Unit => CarrierNode::Unit,
        TyKind::Int(gossamer_types::IntTy::I128) => CarrierNode::I128,
        TyKind::Int(gossamer_types::IntTy::U128) => CarrierNode::U128,
        TyKind::Int(_) => CarrierNode::I64,
        TyKind::Float(gossamer_types::FloatTy::F64) => CarrierNode::F64,
        TyKind::Bool => CarrierNode::Bool,
        TyKind::Char => CarrierNode::Char,
        TyKind::String => CarrierNode::Str,
        TyKind::DynError => CarrierNode::Error,
        _ => return None,
    };
    nodes.push(node);
    Some(())
}

/// Leaked copies of the box metas handed to the trampoline, one per distinct
/// layout. The runtime interns a meta by address into a bounded table, so
/// every artifact naming the same layout shares one address.
static TRAMPOLINE_BOX_METAS: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<Vec<i64>, &'static [i64]>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

fn trampoline_box_meta(blob: &[i64]) -> &'static [i64] {
    let mut metas = TRAMPOLINE_BOX_METAS.lock();
    if let Some(meta) = metas.get(blob) {
        return meta;
    }
    let leaked: &'static [i64] = Box::leak(blob.to_vec().into_boxed_slice());
    metas.insert(blob.to_vec(), leaked);
    leaked
}

/// The meta a carrier of type `ty` is boxed with when it is another carrier's
/// payload: the structural box meta when one is registered, the guarded copy
/// meta otherwise - the same choice the `gos_rt_result_new` lowering makes.
fn carrier_box_meta(tcx: &TyCtxt, ty: Ty) -> Option<&[i64]> {
    tcx.rc_meta(&format!("gos_rc_meta_boxaggr_{}", ty.as_u32()))
        .or_else(|| {
            tcx.aggr_copy_meta(ty)
                .filter(|sym| !sym.is_empty())
                .and_then(|sym| tcx.rc_meta(sym))
        })
}

/// Whether a box laid out by `blob` owns the heap payload of each arm of the
/// carrier at node `at`: a structural meta names a `String` payload word as
/// its child, a guarded meta names a nested box under that arm's
/// discriminant.
fn box_meta_owns_payloads(shape: CarrierShape, at: usize, blob: &[i64]) -> bool {
    use gossamer_abi::rc::{
        RC_CHILD_KIND_SHIFT, RC_CHILD_RC, RC_KIND_STRUCT, RC_KIND_STRUCT_GUARDED, rc_kind,
    };
    const PAYLOAD_WORD: i64 = 1;
    let kind = blob.first().copied().map(rc_kind);
    (0..2).all(|disc| {
        let Some(arm) = shape.arm(at, disc) else {
            return true;
        };
        match shape.node(arm) {
            CarrierNode::Str | CarrierNode::Enum => {
                kind == Some(RC_KIND_STRUCT)
                    && blob.get(4..).is_some_and(|entries| {
                        entries.contains(&((RC_CHILD_RC << RC_CHILD_KIND_SHIFT) | PAYLOAD_WORD))
                    })
            }
            node if node.is_carrier() => {
                kind == Some(RC_KIND_STRUCT_GUARDED)
                    && blob.get(2..).is_some_and(|entries| {
                        entries.chunks_exact(3).any(|entry| {
                            entry[2] == PAYLOAD_WORD && (entry[0] == -1 || entry[0] == disc)
                        })
                    })
            }
            _ => true,
        }
    })
}

/// The box meta of every nested carrier node of the parameter carrier `ty`,
/// indexed by node, or `None` when the trampoline cannot build the value: an
/// arm holds an `errors::Error` (the VM's error value has no native
/// constructor), or a nested carrier has no registered box meta owning the
/// payloads its arms hold.
fn carrier_box_metas(tcx: &TyCtxt, ty: Ty, shape: CarrierShape) -> Option<CarrierBoxMetas> {
    let mut metas = vec![None; shape.len()];
    collect_carrier_box_metas(tcx, ty, shape, 0, &mut metas)?;
    Some(metas.into_boxed_slice())
}

fn collect_carrier_box_metas(
    tcx: &TyCtxt,
    ty: Ty,
    shape: CarrierShape,
    at: usize,
    metas: &mut [Option<&'static [i64]>],
) -> Option<()> {
    let TyKind::Adt { substs, .. } = tcx.kind_of(ty) else {
        return None;
    };
    let arm_tys = substs.types();
    for disc in 0..2 {
        let Some(arm) = shape.arm(at, disc) else {
            continue;
        };
        let arm_ty = *arm_tys.get(usize::try_from(disc).ok()?)?;
        match shape.node(arm) {
            CarrierNode::Error => return None,
            node if node.is_carrier() => {
                let blob = carrier_box_meta(tcx, arm_ty)?;
                if !box_meta_owns_payloads(shape, arm, blob) {
                    return None;
                }
                metas[arm] = Some(trampoline_box_meta(blob));
                collect_carrier_box_metas(tcx, arm_ty, shape, arm, metas)?;
            }
            _ => {}
        }
    }
    Some(())
}

/// [`carrier_box_metas`] for each parameter of `body` whose kind is a
/// carrier, empty for every other parameter; `None` when any carrier
/// parameter cannot be built.
fn param_carrier_box_metas(
    body: &Body,
    tcx: &TyCtxt,
    params: &[JitKind],
) -> Option<Box<[CarrierBoxMetas]>> {
    params
        .iter()
        .zip(1..=body.arity)
        .map(|(kind, pidx)| {
            let ty = body.local_ty(gossamer_mir::Local(pidx));
            match kind {
                JitKind::Carrier(shape) => carrier_box_metas(tcx, ty, *shape),
                JitKind::FrozenBox { .. } => {
                    let (ty, _) = peel_refs(tcx, ty);
                    record_box_meta(tcx, ty).map(|meta| Box::new([Some(meta)]) as CarrierBoxMetas)
                }
                JitKind::DropValue(_) => {
                    let (ty, borrowed) = peel_refs(tcx, ty);
                    if borrowed && writes_through_param(body, gossamer_mir::Local(pidx)) {
                        return None;
                    }
                    let box_ty = drop_type_box(tcx, ty)?;
                    record_box_meta(tcx, box_ty)
                        .map(|meta| Box::new([Some(meta)]) as CarrierBoxMetas)
                }
                _ => Some(Box::default()),
            }
        })
        .collect()
}

/// The `Frozen` sentinel: a `Frozen<T>`, and the box a drop type keeps its
/// record in.
const FROZEN_DEF_LOCAL: u32 = u32::MAX - 60;

/// Whether a box holds `payload` as its record itself (a struct or a tuple)
/// rather than in a one-element tuple of it.
fn is_record_aggregate(tcx: &TyCtxt, payload: Ty) -> bool {
    match tcx.kind_of(payload) {
        TyKind::Tuple(_) => true,
        TyKind::Adt { def, .. } => tcx.struct_field_tys(*def).is_some(),
        _ => false,
    }
}

/// The type of the box a drop type `ty` keeps its record in: its first field.
fn drop_type_box(tcx: &TyCtxt, ty: Ty) -> Option<Ty> {
    let TyKind::Adt { def, substs } = tcx.kind_of(ty) else {
        return None;
    };
    let box_ty = *tcx.adt_field_tys(*def, substs)?.first()?;
    matches!(tcx.kind_of(box_ty), TyKind::Adt { def, .. } if def.local == FROZEN_DEF_LOCAL)
        .then_some(box_ty)
}

/// The meta a box of type `box_ty` is built with, so the trampoline's copy of
/// a record gives its fields back as the compiled program's own box does:
/// the record's structural meta, or a childless one for a record of scalars.
fn record_box_meta(tcx: &TyCtxt, box_ty: Ty) -> Option<&'static [i64]> {
    let TyKind::Adt { substs, .. } = tcx.kind_of(box_ty) else {
        return None;
    };
    let payload = *substs.types().first()?;
    let record = if is_record_aggregate(tcx, payload) {
        payload
    } else {
        tcx.interned(&TyKind::Tuple(vec![payload]))?
    };
    if let Some(blob) = tcx.rc_meta(&format!("gos_rc_meta_boxaggr_{}", record.as_u32())) {
        return Some(trampoline_box_meta(blob));
    }
    let fields = match tcx.kind_of(record) {
        TyKind::Tuple(elems) => elems.clone(),
        TyKind::Adt { def, substs } => tcx.adt_field_tys(*def, substs)?.to_vec(),
        _ => return None,
    };
    let childless = fields.iter().all(|field| {
        matches!(
            tcx.kind_of(*field),
            TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char
        )
    });
    childless.then(|| {
        trampoline_box_meta(&[
            gossamer_abi::rc::RC_KIND_STRUCT | gossamer_abi::rc::RC_KIND_ACYCLIC,
            1,
            0,
            0,
        ])
    })
}

/// Whether `body` writes the value a reference parameter `param` names, not
/// only what its fields reach: a whole replacement of a drop value would give
/// the caller a value the VM cannot hold.
fn writes_through_param(body: &Body, param: gossamer_mir::Local) -> bool {
    body.blocks.iter().any(|block| {
        block.stmts.iter().any(|stmt| {
            matches!(&stmt.kind, gossamer_mir::StatementKind::Assign { place, .. }
                if place.local == param && !place.projection.is_empty())
        })
    })
}

/// `ty` with every reference peeled off, and whether there was one.
fn peel_refs(tcx: &TyCtxt, mut ty: Ty) -> (Ty, bool) {
    let mut was_borrowed = false;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
        was_borrowed = true;
    }
    (ty, was_borrowed)
}

/// Whether `ty` is `&mut [u8]`, which crosses as a view of the caller's bytes.
fn is_mut_byte_slice(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(tcx.kind_of(ty), TyKind::Ref { mutability: gossamer_types::Mutbl::Mut, inner }
        if matches!(tcx.kind_of(*inner), TyKind::Slice(elem)
            if matches!(tcx.kind_of(*elem), TyKind::Int(gossamer_types::IntTy::U8))))
}

/// The kind of a `Vec` or slice of `elem`, or `None` when the trampoline has
/// no marshalling shape for one.
fn sequence_kind(tcx: &TyCtxt, elem: Ty, struct_shapes: &HashMap<Ty, u32>) -> Option<JitKind> {
    // `[i64]` / `[f64]` / `[(i64, f64)]` slices marshal identically to the
    // `Vec<...>` spelling - the runtime object is the same `*mut GosVec` - so
    // the idiomatic slice-param helper (`fn f(xs: &[i64])`) promotes just like
    // its `Vec` twin.
    match tcx.kind_of(elem) {
        TyKind::Int(gossamer_types::IntTy::I64) => Some(JitKind::NativeVecI64),
        TyKind::Float(gossamer_types::FloatTy::F64) => Some(JitKind::NativeVecF64),
        TyKind::Int(gossamer_types::IntTy::U8) => Some(JitKind::NativeVecU8),
        TyKind::Int(gossamer_types::IntTy::I8) => Some(JitKind::NativeVecNarrow(NarrowElem::I8)),
        TyKind::Int(gossamer_types::IntTy::I16) => Some(JitKind::NativeVecNarrow(NarrowElem::I16)),
        TyKind::Int(gossamer_types::IntTy::U16) => Some(JitKind::NativeVecNarrow(NarrowElem::U16)),
        TyKind::Int(gossamer_types::IntTy::I32) => Some(JitKind::NativeVecNarrow(NarrowElem::I32)),
        TyKind::Int(gossamer_types::IntTy::U32) => Some(JitKind::NativeVecNarrow(NarrowElem::U32)),
        TyKind::Bool => Some(JitKind::NativeVecNarrow(NarrowElem::Bool)),
        TyKind::Char => Some(JitKind::NativeVecNarrow(NarrowElem::Char)),
        TyKind::Float(gossamer_types::FloatTy::F32) => {
            Some(JitKind::NativeVecNarrow(NarrowElem::F32))
        }
        // `&Vec<String>` / `&[String]`: a `STRING`-kind `GosVec` whose slots
        // hold owned cstrings, which is the layout both compiled tiers build.
        // Borrowed only - the trampoline owns the vec it builds and deep-frees
        // its strings afterwards, so a body that could consume an element
        // would leave that free reading storage it no longer owns.
        TyKind::String => Some(JitKind::NativeVecStr),
        _ if is_i64_f64_tuple(tcx, elem) => Some(JitKind::NativeVecTupleIF),
        // A `Vec` of a struct of scalars: its elements are the struct's slots,
        // which the struct's registered shape describes.
        _ if is_scalar_struct(tcx, elem) => struct_shapes
            .get(&elem)
            .map(|idx| JitKind::NativeVecStruct(*idx)),
        // `Vec<Vec<i64>>` / `[[i64]]`: an outer vec / slice whose elements are
        // themselves `Vec<i64>` / `[i64]`. Crosses as the AOT nested layout
        // (outer `VEC`-kind slots holding inner `GosVec` pointers); the
        // trampoline builds it once per source Arc. A `&[[i64]]` parameter
        // peels to `Slice(Slice(i64))`, so both outer shapes are accepted.
        _ if is_i64_vec(tcx, elem) => Some(JitKind::NativeVecVecI64),
        _ => None,
    }
}

/// Whether `ty` is a struct whose fields are all scalars or fieldless enums
/// (a variant index), which a `Vec` holds as its slots with nothing to
/// release.
fn is_scalar_struct(tcx: &TyCtxt, ty: Ty) -> bool {
    let TyKind::Adt { def, substs } = tcx.kind_of(ty) else {
        return false;
    };
    tcx.adt_field_tys(*def, substs).is_some_and(|fields| {
        !fields.is_empty()
            && fields.iter().all(|field| match tcx.kind_of(*field) {
                TyKind::Bool | TyKind::Int(_) | TyKind::Float(_) | TyKind::Char => true,
                TyKind::Adt { def, .. } => tcx
                    .enum_variant_tys(*def)
                    .is_some_and(|variants| variants.iter().all(Vec::is_empty)),
                _ => false,
            })
    })
}

fn ty_to_kind(
    tcx: &TyCtxt,
    ty: Ty,
    enum_shapes: &HashMap<u32, u32>,
    struct_shapes: &HashMap<Ty, u32>,
) -> Option<JitKind> {
    if is_mut_byte_slice(tcx, ty) {
        return Some(JitKind::BytesView);
    }
    // References to heap enums / structs are the same native pointer at
    // the ABI (compiled convention) - peel before classifying.
    let (ty, was_borrowed) = peel_refs(tcx, ty);
    trace_ty_to_kind(tcx, ty);
    // A reference to a scalar is an address the body loads through, unlike
    // a reference to a heap value, which is the value's own pointer.
    if was_borrowed
        && !tcx.is_wide_int(ty)
        && matches!(
            tcx.kind_of(ty),
            TyKind::Bool | TyKind::Int(_) | TyKind::Float(_) | TyKind::Char
        )
    {
        return Some(JitKind::ScalarRef);
    }
    match tcx.kind_of(ty) {
        TyKind::Bool => Some(JitKind::Bool),
        TyKind::Int(int) if int.is_wide() => Some(JitKind::Wide {
            unsigned: *int == gossamer_types::IntTy::U128,
        }),
        TyKind::Int(_) => Some(JitKind::I64),
        TyKind::Float(_) => Some(JitKind::F64),
        // A Unicode scalar crosses the boundary as its `u32` code point in an
        // integer register (the compiled-tier `char` ABI); the trampoline
        // re-wraps a returned word as `Value::Char`.
        TyKind::Char => Some(JitKind::Char),
        TyKind::Unit => Some(JitKind::Unit),
        // `signal::Notifier` is the runtime registry's index, an `Int` on
        // the bytecode tier.
        TyKind::Adt { def, .. } if def.local == u32::MAX - 17 => Some(JitKind::I64),
        // A `sync::Mutex`: the runtime lock the VM value holds a share of.
        TyKind::Adt { def, .. } if def.local == u32::MAX - 50 => Some(JitKind::MutexHandle),
        TyKind::Adt { def, substs } if def.local == FROZEN_DEF_LOCAL => {
            let payload = *substs.types().first()?;
            struct_shapes.get(&ty).map(|shape| JitKind::FrozenBox {
                shape: *shape,
                wrapped: !is_record_aggregate(tcx, payload),
            })
        }
        TyKind::Adt { def, .. } if tcx.is_drop_type(*def) => {
            let box_ty = drop_type_box(tcx, ty)?;
            struct_shapes
                .get(&box_ty)
                .map(|shape| JitKind::DropValue(*shape))
        }
        // Heap enums with a registered VM-side shape cross as native
        // tagged pointers; the body works on the compiled-tier
        // representation directly (zero conversion).
        TyKind::Adt { def, .. } if tcx.is_rc_managed(ty) => enum_shapes
            .get(&def.local)
            .map(|idx| JitKind::EnumPtr(*idx)),
        // An enum no variant of which carries a field is its variant index on
        // the compiled tiers, the word its by-index shape reads and writes.
        TyKind::Adt { def, .. }
            if enum_shapes.contains_key(&def.local)
                && tcx
                    .enum_variant_tys(*def)
                    .is_some_and(|variants| variants.iter().all(Vec::is_empty)) =>
        {
            enum_shapes
                .get(&def.local)
                .map(|idx| JitKind::EnumPtr(*idx))
        }
        // A carrier crosses by value; a reference to one is a pointer to a
        // caller slot the trampoline has no write-back path for.
        TyKind::Adt { def, .. }
            if (def.local == u32::MAX || def.local == u32::MAX - 1) && was_borrowed =>
        {
            None
        }
        // `Result<Enum, errors::Error>`: a return whose `Ok` payload is a
        // registered heap enum, kept native as a handle on the VM side.
        TyKind::Adt { def, substs }
            if def.local == u32::MAX
                && substs
                    .types()
                    .get(1)
                    .is_some_and(|err| matches!(tcx.kind_of(*err), TyKind::DynError))
                && substs.types().first().is_some_and(|ok| {
                    matches!(tcx.kind_of(*ok), TyKind::Adt { def, .. }
                        if tcx.is_rc_managed(*ok) && enum_shapes.contains_key(&def.local))
                }) =>
        {
            let TyKind::Adt { def: ok_def, .. } = tcx.kind_of(*substs.types().first()?) else {
                return None;
            };
            enum_shapes
                .get(&ok_def.local)
                .map(|idx| JitKind::ResultEnumPtr(*idx))
        }
        // Every other `Option` / `Result`: the two words, classified arm by
        // arm so each payload word is read as what its own type stores.
        TyKind::Adt { def, .. } if def.local == u32::MAX || def.local == u32::MAX - 1 => {
            carrier_shape(tcx, ty, enum_shapes, struct_shapes).map(JitKind::Carrier)
        }
        // An all-scalar user struct with a registered VM-side shape
        // crosses as a pointer to its flat field-slot block (the
        // compiled tier's struct layout - no RC header). Only structs
        // the interpreter registered (all-scalar fields) appear here, so
        // the marshal is always O(field count) with no heap children. A
        // generic struct has one shape per instantiation.
        TyKind::Adt { .. } if struct_shapes.contains_key(&ty) => {
            struct_shapes.get(&ty).map(|idx| JitKind::StructPtr(*idx))
        }
        // `String` and `Vec<i64>` cross as the runtime's native pointer
        // (the flat-ABI shape `mir_ty_to_cabi` emits: a single pointer
        // slot). The trampoline builds a fresh runtime object from the
        // VM value at the call boundary and reclaims it after the call,
        // so the body sees the same `*mut c_char` / `*mut GosVec` shape
        // the AOT tier passes (zero in-body conversion).
        TyKind::String => Some(JitKind::NativeStr),
        // `[T; N]` over a scalar element: a flat block of N slots, distinct
        // from the `Vec` / slice spellings above - the compiled tier indexes
        // it by static stride against a statically known length, with no
        // `GosVec` header in front of the elements.
        TyKind::Array { elem, len } if array_elem_class(tcx, *elem).is_some() => {
            let class = array_elem_class(tcx, *elem)?;
            u32::try_from(len.to_usize())
                .ok()
                .map(|n| JitKind::ArrayBlockPtr(n, class))
        }
        TyKind::Vec(elem) | TyKind::Slice(elem) => sequence_kind(tcx, *elem, struct_shapes),
        // `U8Vec` (prelude sentinel `u32::MAX - 20`): a byte-buffer handle.
        // The trampoline copies its bytes through a fresh native `GosU8Vec`
        // and copies the mutations back. Other prelude handles (WaitGroup,
        // I64Vec) are cross-goroutine shared state the VM keeps in its own
        // registry and stay on bytecode (no `JitKind`), so they fall through
        // below. A `Mutex` (above) and an atomic are the runtime's own objects,
        // which both tiers share: a `Mutex` crosses as a parameter, and either
        // crosses as a field of a struct shape.
        TyKind::Adt { def, .. } if def.local == u32::MAX - 20 => Some(JitKind::U8VecHandle),
        // A tuple of two to four scalars / heap enums is marshalled as a tuple
        // RETURN (the `(Node, i64)` / `(i64, i64)` constructor shape). Every
        // element must classify; otherwise stay on bytecode. `body_kinds`
        // rejects this as a parameter - it is a return-only marshalling shape.
        // A packed tuple shares its words between elements, which this
        // word-per-element shape cannot read, so it stays on bytecode.
        TyKind::Tuple(elems)
            if (2..=TUPLE_RETURN_MAX).contains(&elems.len()) && tcx.packed_layout(ty).is_none() =>
        {
            let kinds = elems
                .iter()
                .map(|elem| ty_to_tuple_elem(tcx, *elem, enum_shapes))
                .collect::<Option<Vec<_>>>()?;
            TupleElems::new(&kinds).map(JitKind::TupleReturn)
        }
        // Remaining aggregates (larger `Tuple`, struct `Adt`, `Vec` of
        // unsupported element, channels …) stay on bytecode: the
        // trampoline has no marshalling shape for them yet, and
        // JIT-promoting them risks segfaults at the boundary.
        _ => None,
    }
}

/// Classifies one tuple element type into a [`TupleElem`] for tuple-return
/// marshalling, or `None` when it is not a scalar / heap-enum the trampoline
/// can decode (a nested tuple, `Vec`, struct, …). References peel first.
fn ty_to_tuple_elem(
    tcx: &TyCtxt,
    ty: Ty,
    enum_shapes: &HashMap<u32, u32>,
) -> Option<crate::jit::TupleElem> {
    use crate::jit::TupleElem;
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    match tcx.kind_of(ty) {
        TyKind::Int(_) => Some(TupleElem::I64),
        TyKind::Float(_) => Some(TupleElem::F64),
        TyKind::Bool => Some(TupleElem::Bool),
        TyKind::Char => Some(TupleElem::Char),
        TyKind::String => Some(TupleElem::Str),
        TyKind::Adt { def, .. } if tcx.is_rc_managed(ty) => {
            enum_shapes.get(&def.local).copied().map(TupleElem::Enum)
        }
        _ => None,
    }
}

/// Registers every `gos_rt_*` runtime helper against the JIT builder so
/// compiled bodies can call into the runtime in-process.
///
/// The names and addresses come from the table the runtime generates from
/// its own definitions, so every helper the runtime defines resolves here
/// with no per-name arm to keep in step. Returns the registered names so the
/// JIT-eligibility check can identify a body that calls something the
/// runtime does not define.
/// The libraries the foreign calls in `bodies` name with `#[link]`, which a
/// foreign symbol is looked up in before the process's own modules.
/// The first body calling or naming a foreign symbol that neither the process
/// nor the libraries `bodies` link define.
fn body_with_unresolved_foreign_symbol(bodies: &[Body]) -> Option<String> {
    let libraries = foreign_libraries(bodies);
    bodies.iter().find_map(|body| {
        body.blocks
            .iter()
            .flat_map(|block| &block.stmts)
            .filter_map(|stmt| match &stmt.kind {
                gossamer_mir::StatementKind::Assign {
                    rvalue: gossamer_mir::Rvalue::CallIntrinsic { name, .. },
                    ..
                } => gossamer_mir::ForeignCall::parse(name)
                    .map(|call| call.symbol)
                    .or_else(|| gossamer_mir::ForeignStatic::parse(name).map(|g| g.symbol)),
                _ => None,
            })
            .any(|symbol| {
                gossamer_runtime::c_abi::ffi::resolve_symbol(symbol, &libraries).is_none()
            })
            .then(|| body.name.clone())
    })
}

fn foreign_libraries(bodies: &[Body]) -> Vec<String> {
    let mut libraries: Vec<String> = Vec::new();
    for body in bodies {
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let gossamer_mir::StatementKind::Assign {
                    rvalue: gossamer_mir::Rvalue::CallIntrinsic { name, .. },
                    ..
                } = &stmt.kind
                    && let Some(linked) = gossamer_mir::ForeignCall::parse(name)
                        .map(|call| call.library)
                        .or_else(|| gossamer_mir::ForeignStatic::parse(name).map(|g| g.library))
                {
                    // A declaration's libraries are joined by `,`.
                    for library in linked.split(',').filter(|name| !name.is_empty()) {
                        if !libraries.iter().any(|known| known == library) {
                            libraries.push(library.to_string());
                        }
                    }
                }
            }
        }
    }
    libraries
}

fn register_runtime_symbols(builder: &mut JITBuilder) -> std::collections::HashSet<&'static str> {
    // The data compiled code reads: the yield-request byte every loop poll
    // tests, and the state an inline retain or release reads.
    for (name, addr) in gossamer_runtime::symbols::data_entries() {
        builder.symbol(name, addr);
    }
    gossamer_runtime::symbols::entries()
        .map(|(name, addr)| {
            builder.symbol(name, addr.cast::<u8>());
            name
        })
        .collect()
}

#[cfg(test)]
mod promotion_report_tests {
    use super::{
        jit_compile_body_names, jit_entry_body_names, jit_local_ty_needs_bytecode,
        jit_promotion_report,
    };
    use gossamer_lex::{SourceMap, Span};
    use gossamer_mir::{
        BasicBlock, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Terminator,
    };
    use gossamer_resolve::DefId;
    use gossamer_types::{ArrayLen, IntTy, Mutbl, Substs, TyCtxt, TyKind};
    use std::collections::HashMap;

    fn span() -> Span {
        let mut map = SourceMap::new();
        let file = map.add_file("jit-report.gos", "");
        Span::new(file, 0, 0)
    }

    fn body(name: &str, ty: gossamer_types::Ty, loop_back: bool) -> Body {
        let span = span();
        Body {
            name: name.to_string(),
            def: None,
            arity: 0,
            locals: vec![LocalDecl {
                ty,
                debug_name: None,
                mutable: false,
                region: false,
            }],
            blocks: vec![BasicBlock {
                id: BlockId(0),
                stmts: Vec::new(),
                terminator: if loop_back {
                    Terminator::Goto { target: BlockId(0) }
                } else {
                    Terminator::Return
                },
                span,
                terminator_span: None,
                terminator_inlined: None,
            }],
            span,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn a_call_to_a_calling_back_binding_keeps_its_body_on_the_vm() {
        let mut tcx = TyCtxt::new();
        let mut b = body("caller", tcx.unit(), false);
        b.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_binding_host__call".to_string())),
            args: Vec::new(),
            destination: Place::local(Local(0)),
            target: None,
        };
        assert!(super::calls_vm_binding(&b, &[]));
        assert!(!super::calls_vm_binding(&b, &["gos_binding_host__call"]));
    }

    /// A looping body over one `&mut` parameter of `elem`'s vector.
    fn mut_vec_body(tcx: &mut TyCtxt, elem: gossamer_types::Ty) -> Body {
        let unit = tcx.intern(TyKind::Unit);
        let vec_ty = tcx.intern(TyKind::Vec(elem));
        let param = tcx.intern(TyKind::Ref {
            mutability: gossamer_types::Mutbl::Mut,
            inner: vec_ty,
        });
        let mut b = body("flip", unit, true);
        b.arity = 1;
        b.locals.push(LocalDecl {
            ty: param,
            debug_name: None,
            mutable: false,
            region: false,
        });
        b
    }

    /// A `&mut` vector is marshalled by copy in both directions, so its body is
    /// compiled for compiled callers but never entered from the VM, where a
    /// bytecode loop would pay the copy on every call.
    #[test]
    fn a_mut_vector_body_compiles_without_becoming_a_vm_entry() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let u8_ty = tcx.intern(TyKind::Int(IntTy::U8));
        for elem in [i64_ty, u8_ty] {
            let bodies = vec![mut_vec_body(&mut tcx, elem)];
            let admitted = jit_compile_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
            assert!(admitted.contains("flip"), "{admitted:?}");
            let entries = jit_entry_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
            assert!(entries.is_empty(), "{entries:?}");
        }
    }

    #[test]
    fn a_mut_vector_of_strings_stays_on_bytecode() {
        let mut tcx = TyCtxt::new();
        let string_ty = tcx.intern(TyKind::String);
        let bodies = vec![mut_vec_body(&mut tcx, string_ty)];
        let admitted = jit_compile_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert!(admitted.is_empty(), "{admitted:?}");
    }

    #[test]
    fn report_is_stable_sorted_and_machine_categorized() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let map_ty = tcx.intern(TyKind::HashMap {
            key: i64_ty,
            value: i64_ty,
            ordered: false,
        });
        let bodies = vec![
            body("z_hot", i64_ty, true),
            body("a_map_boundary", map_ty, false),
        ];
        let enums = HashMap::new();
        let structs = HashMap::new();
        let first = jit_promotion_report(&bodies, &tcx, &enums, &structs);
        let second = jit_promotion_report(&bodies, &tcx, &enums, &structs);
        assert_eq!(first, second, "report must be deterministic");
        assert_eq!(first[0].name, "a_map_boundary");
        assert!(!first[0].admitted);
        assert!(first[0].reasons.contains(&"unsupported-boundary"));
        assert_eq!(first[1].name, "z_hot");
        assert!(
            first[1].admitted,
            "repeatedly entered loop helpers can promote"
        );
    }

    #[test]
    fn unlowerable_dependency_rejects_caller() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let bytecode_only = tcx.intern(TyKind::Error);
        let mut caller = body("caller", i64_ty, true);
        let span = caller.span;
        caller.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("unsupported".to_string())),
            args: Vec::new(),
            destination: Place::local(Local(0)),
            target: Some(BlockId(1)),
        };
        caller.blocks.push(BasicBlock {
            id: BlockId(1),
            stmts: Vec::new(),
            terminator: Terminator::Goto { target: BlockId(1) },
            span,
            terminator_span: None,
            terminator_inlined: None,
        });
        let bodies = vec![caller, body("unsupported", bytecode_only, false)];
        let admitted = jit_compile_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert!(
            admitted.is_empty(),
            "unlowerable native dependency should reject its caller too: {admitted:?}"
        );
        let entries = jit_entry_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert!(
            entries.is_empty(),
            "caller with unsupported dependency must not become a VM entry: {entries:?}"
        );
    }

    #[test]
    fn unsupported_method_dependency_rejects_dynamic_leaf_name_caller() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let bytecode_only = tcx.intern(TyKind::Error);
        let mut caller = body("main", i64_ty, true);
        let span = caller.span;
        caller.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("next".to_string())),
            args: Vec::new(),
            destination: Place::local(Local(0)),
            target: Some(BlockId(1)),
        };
        caller.blocks.push(BasicBlock {
            id: BlockId(1),
            stmts: Vec::new(),
            terminator: Terminator::Goto { target: BlockId(1) },
            span,
            terminator_span: None,
            terminator_inlined: None,
        });
        let bodies = vec![caller, body("Counter::next", bytecode_only, false)];
        let admitted = jit_compile_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert!(
            admitted.is_empty(),
            "dynamic method dispatch must retain its unsupported dependency: {admitted:?}"
        );
    }

    #[test]
    fn scalar_map_returning_dependency_uses_native_only_abi() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let map_ty = tcx.intern(TyKind::HashMap {
            key: i64_ty,
            value: i64_ty,
            ordered: false,
        });
        let mut caller = body("caller", i64_ty, true);
        let span = caller.span;
        caller.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("build".to_string())),
            args: Vec::new(),
            destination: Place::local(Local(0)),
            target: Some(BlockId(1)),
        };
        caller.blocks.push(BasicBlock {
            id: BlockId(1),
            stmts: Vec::new(),
            terminator: Terminator::Goto { target: BlockId(1) },
            span,
            terminator_span: None,
            terminator_inlined: None,
        });

        let bodies = vec![caller, body("build", map_ty, false)];
        let admitted = jit_compile_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert_eq!(
            admitted,
            std::collections::HashSet::from(["build".to_string(), "caller".to_string()]),
            "a map the typed runtime helpers store directly links natively"
        );
        // The VM keeps its own map representation, so the dependency stays off
        // the trampoline while its caller remains a valid entry.
        let entries = jit_entry_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert_eq!(
            entries,
            std::collections::HashSet::from(["caller".to_string()])
        );
    }

    #[test]
    fn fixed_array_reference_dependency_uses_native_only_abi() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let body_def = DefId::local(17);
        let body_ty = tcx.intern(TyKind::Adt {
            def: body_def,
            substs: Substs::new(),
        });
        tcx.register_struct_fields(body_def, vec![i64_ty]);
        let array_ty = tcx.intern(TyKind::Array {
            elem: body_ty,
            len: ArrayLen::Concrete(5),
        });
        let array_ref_ty = tcx.intern(TyKind::Ref {
            mutability: Mutbl::Not,
            inner: array_ty,
        });

        let mut main = body("main", i64_ty, true);
        let span = main.span;
        main.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("energy".to_string())),
            args: Vec::new(),
            destination: Place::local(Local(0)),
            target: Some(BlockId(1)),
        };
        main.blocks.push(BasicBlock {
            id: BlockId(1),
            stmts: Vec::new(),
            terminator: Terminator::Goto { target: BlockId(1) },
            span,
            terminator_span: None,
            terminator_inlined: None,
        });
        let mut energy = body("energy", i64_ty, false);
        energy.arity = 1;
        energy.locals.push(LocalDecl {
            ty: array_ref_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });

        let bodies = vec![main, energy];
        let admitted = jit_compile_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert_eq!(
            admitted,
            std::collections::HashSet::from(["energy".to_string(), "main".to_string()])
        );
        let entries = jit_entry_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert_eq!(
            entries,
            std::collections::HashSet::from(["main".to_string()])
        );
    }

    #[test]
    fn straight_line_link_dependency_is_not_a_vm_entry() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let mut main = body("main", i64_ty, true);
        let span = main.span;
        main.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("rand".to_string())),
            args: Vec::new(),
            destination: Place::local(Local(0)),
            target: Some(BlockId(1)),
        };
        main.blocks.push(BasicBlock {
            id: BlockId(1),
            stmts: Vec::new(),
            terminator: Terminator::Goto { target: BlockId(1) },
            span,
            terminator_span: None,
            terminator_inlined: None,
        });
        let bodies = vec![main, body("rand", i64_ty, false)];
        let admitted = jit_compile_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert_eq!(
            admitted,
            std::collections::HashSet::from(["main".to_string(), "rand".to_string()])
        );
        let entries = jit_entry_body_names(&bodies, &tcx, &HashMap::new(), &HashMap::new());
        assert_eq!(
            entries,
            std::collections::HashSet::from(["main".to_string()])
        );
    }

    /// Builds an append-in-a-loop body whose accumulator is `target`.
    fn string_builder_body(tcx: &mut TyCtxt, target: Operand, param: bool) -> Body {
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let string_ty = tcx.intern(TyKind::String);
        let mut_str_ty = tcx.intern(TyKind::Ref {
            mutability: gossamer_types::Mutbl::Mut,
            inner: string_ty,
        });
        let mut builder = body("build", i64_ty, true);
        let span = builder.span;
        if param {
            builder.arity = 1;
            builder.locals.push(LocalDecl {
                ty: mut_str_ty,
                debug_name: None,
                mutable: true,
                region: false,
            });
        } else {
            builder.locals.push(LocalDecl {
                ty: string_ty,
                debug_name: None,
                mutable: true,
                region: false,
            });
        }
        builder.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_str_append_bytes".to_string())),
            args: vec![target],
            destination: Place::local(Local(0)),
            target: Some(BlockId(1)),
        };
        builder.blocks.push(BasicBlock {
            id: BlockId(1),
            stmts: Vec::new(),
            terminator: Terminator::Goto { target: BlockId(1) },
            span,
            terminator_span: None,
            terminator_inlined: None,
        });
        builder
    }

    /// An accumulator the body owns grows in place, so the builder loop is
    /// linear and worth compiling; one reached through a `&mut String`
    /// parameter is still held by the caller, so each append copies the
    /// prefix and the loop stays where it is linear.
    #[test]
    fn string_builder_compiles_for_a_local_accumulator_only() {
        let mut tcx = TyCtxt::new();
        let local_acc = string_builder_body(&mut tcx, Operand::Copy(Place::local(Local(1))), false);
        let admitted = jit_compile_body_names(&[local_acc], &tcx, &HashMap::new(), &HashMap::new());
        assert_eq!(
            admitted,
            std::collections::HashSet::from(["build".to_string()]),
            "a local accumulator compiles: {admitted:?}"
        );

        let param_acc = string_builder_body(&mut tcx, Operand::Copy(Place::local(Local(1))), true);
        let admitted = jit_compile_body_names(&[param_acc], &tcx, &HashMap::new(), &HashMap::new());
        assert!(
            admitted.is_empty(),
            "a `&mut String` parameter accumulator stays on bytecode: {admitted:?}"
        );
    }

    #[test]
    fn internal_aggregate_locals_do_not_block_promotion() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let string_ty = tcx.intern(TyKind::String);
        let vec_string_ty = tcx.intern(TyKind::Vec(string_ty));
        let pair_ty = tcx.intern(TyKind::Tuple(vec![i64_ty, string_ty]));
        let def = DefId::local(7);
        let record_ty = tcx.intern(TyKind::Adt {
            def,
            substs: Substs::new(),
        });
        tcx.register_struct_fields(def, vec![pair_ty]);
        let record_vec_ty = tcx.intern(TyKind::Vec(record_ty));

        assert!(!jit_local_ty_needs_bytecode(&tcx, vec_string_ty));
        assert!(!jit_local_ty_needs_bytecode(&tcx, record_vec_ty));
    }

    #[test]
    fn recursive_user_enum_and_internal_option_are_safe() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
        let tree_def = DefId::local(9);
        let tree_ty = tcx.intern(TyKind::Adt {
            def: tree_def,
            substs: Substs::new(),
        });
        tcx.register_enum_variant_tys(tree_def, vec![vec![], vec![i64_ty, tree_ty, tree_ty]]);
        let option_ty = tcx.intern(TyKind::Adt {
            def: DefId::local(u32::MAX - 1),
            substs: Substs::from_types([i64_ty]),
        });
        let option_ref_ty = tcx.intern(TyKind::Ref {
            mutability: Mutbl::Not,
            inner: option_ty,
        });

        assert!(!jit_local_ty_needs_bytecode(&tcx, tree_ty));
        assert!(!jit_local_ty_needs_bytecode(&tcx, option_ty));
        assert!(!jit_local_ty_needs_bytecode(&tcx, option_ref_ty));

        let mut pop_loop = body("pop_loop", i64_ty, true);
        pop_loop.locals.push(LocalDecl {
            ty: option_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let admitted = jit_compile_body_names(&[pop_loop], &tcx, &HashMap::new(), &HashMap::new());
        assert_eq!(
            admitted,
            std::collections::HashSet::from(["pop_loop".to_string()]),
            "an internal Option result such as discarded Vec::pop must not block promotion"
        );
    }
}

#[cfg(test)]
mod failure_isolation_tests {
    use super::compile_bodies_dropping_failures;
    use gossamer_lex::SourceMap;
    use gossamer_mir::{
        BasicBlock, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Rvalue, Statement,
        StatementKind, Terminator,
    };
    use gossamer_types::{IntTy, TyCtxt};
    use std::collections::HashMap;

    /// `fn <name>() -> i64 { <rvalue> }`.
    fn body(name: &str, ty: gossamer_types::Ty, rvalue: Rvalue) -> Body {
        let mut map = SourceMap::new();
        let file = map.add_file("jit-isolation.gos", "");
        let span = gossamer_lex::Span::new(file, 0, 0);
        Body {
            name: name.to_string(),
            def: None,
            arity: 0,
            locals: vec![LocalDecl {
                ty,
                debug_name: None,
                mutable: false,
                region: false,
            }],
            blocks: vec![BasicBlock {
                id: BlockId(0),
                stmts: vec![Statement {
                    span,
                    inlined: None,
                    kind: StatementKind::Assign {
                        place: Place::local(Local(0)),
                        rvalue,
                    },
                }],
                terminator: Terminator::Return,
                span,
                terminator_span: None,
                terminator_inlined: None,
            }],
            span,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn an_unlowerable_body_does_not_take_the_rest_of_the_module_with_it() {
        let mut tcx = TyCtxt::new();
        let i64_ty = tcx.int_ty(IntTy::I64);
        let bodies = vec![
            body(
                "broken",
                i64_ty,
                Rvalue::CallIntrinsic {
                    name: "definitely_not_a_lowered_intrinsic",
                    args: Vec::new(),
                },
            ),
            body(
                "healthy",
                i64_ty,
                Rvalue::Use(Operand::Const(ConstValue::Int(7))),
            ),
        ];
        let artifact = compile_bodies_dropping_failures(
            bodies,
            &tcx,
            &HashMap::new(),
            &HashMap::new(),
            &|_, _| None,
        )
        .expect("an un-lowerable body must not fail the whole module");
        assert!(
            artifact.functions.contains_key("healthy"),
            "the lowerable body keeps its native entry"
        );
        assert!(
            !artifact.functions.contains_key("broken"),
            "the un-lowerable body stays on the bytecode VM"
        );
    }
}
