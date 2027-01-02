#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::needless_range_loop)]
#![allow(clippy::wildcard_imports)]
#![allow(clippy::similar_names)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::option_if_let_else)]
#![allow(clippy::match_same_arms)]
#![allow(clippy::if_not_else)]
#![allow(clippy::single_match_else)]
#![allow(clippy::needless_pass_by_value)]
#![allow(clippy::manual_let_else)]
#![allow(clippy::redundant_else)]
#![allow(clippy::collapsible_if)]
#![allow(clippy::collapsible_else_if)]
#![allow(clippy::map_unwrap_or)]
#![allow(clippy::struct_excessive_bools)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::unnecessary_wraps)]
#![allow(clippy::large_enum_variant)]
#![allow(clippy::if_same_then_else)]
#![allow(clippy::single_match)]
#![allow(clippy::useless_conversion)]

use std::collections::HashMap;

use gossamer_ast::Ident;
use gossamer_hir::{
    HirAdtKind, HirBinaryOp, HirBlock, HirExpr, HirExprKind, HirFn, HirItem, HirItemKind,
    HirLiteral, HirMatchArm, HirPat, HirPatKind, HirProgram, HirStmt, HirStmtKind, HirUnaryOp,
};
use gossamer_lex::Span;
use gossamer_types::{Ty, TyCtxt};

use crate::ir::{
    BasicBlock, BinOp, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Rvalue,
    Statement, StatementKind, Terminator, UnOp,
};

use super::*;

pub(crate) struct Builder<'a> {
    pub(crate) tcx: &'a mut TyCtxt,
    pub(crate) locals: Vec<LocalDecl>,
    pub(crate) blocks: Vec<BasicBlock>,
    pub(crate) current: Option<BlockId>,
    pub(crate) scopes: Vec<HashMap<String, Local>>,
    /// Locals a `let` has published under a name. Such a local is the
    /// binding's own storage for the rest of its scope, so no later
    /// rebinding may re-point the call that defines it.
    pub(crate) named_locals: std::collections::HashSet<Local>,
    /// The first local the statement being lowered created: the cleanup
    /// point after a statement gives back the temporaries from here on
    /// whose type holds a cleanup.
    pub(crate) statement_locals_start: usize,
    /// Temporaries a cleanup point has already given back. A statement that
    /// holds a block reaches the block's temporaries too, which the block's
    /// own statements gave back at theirs.
    pub(crate) given_back_temps: std::collections::HashSet<Local>,
    /// The local each `match` scrutinee was lowered into, by the scrutinee's
    /// HIR id, for the release of a temporary scrutinee an arm makes.
    pub(crate) temp_scrutinees: HashMap<u32, Local>,
    /// Names bound to a direct local reference. These names resolve to the
    /// source local, while deref lowering uses the marker to avoid adding a
    /// second physical dereference to that source place.
    pub(crate) reference_aliases: Vec<HashMap<String, Local>>,
    pub(crate) fn_span: Span,
    /// Span of the expression being lowered, which a block terminated while
    /// lowering it records as its terminator's span.
    pub(crate) expr_span: Span,
    pub(crate) structs: &'a HashMap<String, Vec<String>>,
    pub(crate) struct_defs: &'a HashMap<gossamer_resolve::DefId, String>,
    pub(crate) enums: &'a EnumIndex,
    pub(crate) impl_methods: &'a HashMap<String, Option<Ty>>,
    /// Declared receiver type for each mangled user impl method.
    pub(crate) impl_method_receivers: &'a HashMap<String, Ty>,
    /// Declared receiver and argument types for each mangled impl method.
    pub(crate) impl_method_inputs: &'a HashMap<String, Vec<Ty>>,
    /// Declared return types by callable name (free fns bare,
    /// impl methods mangled). See `collect_fn_ret_names`.
    pub(crate) fn_ret_names: &'a HashMap<String, Ty>,
    pub(crate) fn_returns: &'a HashMap<gossamer_resolve::DefId, Ty>,
    pub(crate) fn_inputs: &'a HashMap<gossamer_resolve::DefId, Vec<Ty>>,
    /// Per-parameter read-only summary by callee; see `collect_shareable_params`.
    pub(crate) fn_param_shareable: &'a crate::lower::helpers::escape::ShareSummaries,
    /// Struct-literal operands that share their value's storage; see
    /// [`crate::ir::Body::shared_stores`].
    pub(crate) shared_stores: Vec<(Local, usize)>,
    /// Comparison operands placed in storage of their own; see
    /// [`crate::ir::Body::lent_slots`].
    pub(crate) lent_slots: Vec<Local>,
    pub(crate) consts: &'a HashMap<gossamer_resolve::DefId, ConstValue>,
    /// Scalar `static mut` items promoted to real mutable module globals,
    /// keyed by `DefId`. A path reading one lowers to a [`Rvalue::StaticLoad`]
    /// and an assignment writing one to a [`StatementKind::StaticStore`].
    pub(crate) mut_statics: &'a HashMap<gossamer_resolve::DefId, crate::ir::StaticRef>,
    /// Declaration initializer for every top-level `const` / non-`mut`
    /// `static` item, keyed by `DefId`. A path resolving to one of these
    /// with no `consts` entry (a heap-typed initializer, which
    /// [`ConstValue`] cannot represent) re-lowers this expression at the
    /// reference site instead of falling through to the function-value path.
    pub(crate) const_inits: &'a HashMap<gossamer_resolve::DefId, HirExpr>,
    /// What each function may do with its arguments, which decides whether a
    /// call inside a loop body keeps the body eligible for an automatic arena
    /// region. See `collect_program_effects`.
    pub(crate) region_effects: &'a crate::lower::helpers::effects::ProgramEffects,
    /// Lifted one-parameter closures whose body has no observable effect,
    /// valued by whether the body reads the parameter's first tuple field.
    /// See `collect_effect_free_pair_keys`.
    pub(crate) effect_free_pair_keys: &'a HashMap<String, bool>,
    pub(crate) local_struct: HashMap<Local, String>,
    /// Scalar receivers borrowed mutably for a `&mut self` method, keyed by
    /// the reference local and valued by the place it borrowed. A scalar has
    /// no machine address of its own on the JIT tier, so the borrow points at
    /// a materialised slot; reloading the place from that slot after the call
    /// is what carries the callee's write back.
    pub(crate) mut_receiver_reloads: HashMap<Local, Local>,
    /// The statics lent by `&mut` to the call being lowered, whose values are
    /// published once it returns.
    pub(crate) lent_statics: Vec<crate::ir::StaticRef>,
    /// Arrays a call borrows mutably through a packed copy, keyed by the
    /// local the call is handed (the copy, or a window of it) and valued by
    /// the copy and the array's storage. An array keeps one word per element
    /// where a vector packs narrower elements, so the callee writes the copy
    /// and the call's continuation stores it back into the array.
    pub(crate) array_write_backs: HashMap<Local, (Local, Local)>,
    /// For locals that hold an array/tuple whose element type is a
    /// known struct, records that struct's name. Used to resolve
    /// field projections through `a[i].x` when the type checker left
    /// the element type as an unresolved inference variable.
    pub(crate) local_elem_struct: HashMap<Local, String>,
    pub(crate) local_closure: HashMap<Local, String>,
    /// Locals that hold a function-name constant (e.g. a synthesised
    /// closure body like `__closure_0` bound through a let). Tracked
    /// so that calling the local dispatches to the named function by
    /// direct call rather than treating the local as a closure env
    /// pointer.
    pub(crate) local_fn_name: HashMap<Local, String>,
    /// The function each closure environment wraps, by local, so a call
    /// through the local calls that function directly.
    pub(crate) local_wrapped_fn: HashMap<Local, String>,
    /// Runtime-shape tag for locals whose static MIR type doesn't
    /// distinguish the stdlib type behind them (everything ends
    /// up as `i64` / pointer once erased). Method dispatch reads
    /// this tag to pick the right runtime helper for `fs.string(...)`,
    /// `client.get(...)`, `req.send()`, etc.
    pub(crate) local_runtime_kind: HashMap<Local, &'static str>,
    /// In a lifted closure, the runtime kind of each handle it captures, by
    /// the environment byte offset its prologue loads the capture from.
    pub(crate) capture_kinds: HashMap<i64, &'static str>,
    /// Erased heap handles that must dispatch to min-heap runtime helpers
    /// even though the handle ABI is still a `GosVec<i64>`.
    pub(crate) local_binary_heap_min_i64: std::collections::HashSet<Local>,
    /// Lazy iterator-state locals whose slots hold the address of each
    /// element rather than its value. The state's type names the element, and
    /// an element wider than one slot can be either this or the dedicated pair
    /// state, so which one a local holds is recorded where it is built.
    pub(crate) local_aggr_iter: std::collections::HashSet<Local>,
    /// Locals that hold a value this body just built and nothing else names -
    /// a fold's accumulator, a collection a constructor filled - so a binding
    /// initialised from one takes the value as it is.
    pub(crate) fresh_results: std::collections::HashSet<Local>,
    /// What `is_owned_carrier_payload` and `holds_owned_carrier_payload`
    /// read of the statements built so far, kept as each is emitted.
    pub(crate) carrier_reads: stmt::CarrierReads,
    /// Per-local field layout for synthesised aggregates produced by
    /// the declarative `flag::define(...)` lowering. Maps the result
    /// local to a `Vec<(long_name, cell_kind)>` indexed by field
    /// position. Field access `flags.<long>` consults this table to
    /// emit the right `Field(idx)` projection plus the corresponding
    /// `flag::Cell::*` runtime kind tag.
    pub(crate) local_define_layout: HashMap<Local, Vec<(String, &'static str)>>,
    pub(crate) param_locals: std::collections::HashSet<Local>,
    /// Locals a `let` with a single binding not declared `mut` introduced.
    pub(crate) immutable_let_locals: std::collections::HashSet<Local>,
    /// Locals a `let` with a single binding declared `mut` introduced.
    pub(crate) mutable_let_locals: std::collections::HashSet<Local>,
    /// Where the function body writes each binding; `None` for a body built
    /// without it, which then treats every binding as written.
    pub(crate) body_writes: Option<body_writes::BodyWrites>,
    /// See [`crate::ir::Body::lent_copies`].
    pub(crate) lent_copies: Vec<Local>,
    /// The locals [`Self::lent_copies`] are copied from.
    pub(crate) lent_copy_sources: Vec<Local>,
    /// Loop contexts visible at the current lowering point. The
    /// innermost loop is at the back. Each entry pairs the
    /// `continue`-target (the loop header) with the `break`-target
    /// (the block emitted right after the loop). `lower_loop` /
    /// `lower_while` push on entry and pop on exit;
    /// `HirExprKind::Break` / `Continue` lookup the back of the
    /// stack to terminate to the right block.
    pub(crate) loop_stack: Vec<LoopContext>,
    /// The label of the loop currently being lowered, set by the
    /// `Loop` / `While` lowering site just before it descends into the
    /// loop builder. Each loop builder takes it at entry (before
    /// lowering the iterand / body) and records it on the `LoopContext`
    /// it pushes, so labelled `break`/`continue` can target the right
    /// loop. `None` for an unlabelled loop.
    pub(crate) pending_loop_label: Option<String>,
    /// When set, `gos_rt_result_payload` + field/tuple-binding emissions
    /// for a Result/Option match arm are deferred into this block instead
    /// of the pre-branch header. Prevents unconditional null-deref when
    /// the scrutinee is None/Err on a subsequent loop iteration.
    pub(crate) payload_defer_block: Option<BlockId>,
    /// Nesting depth of `runtime::arena_push` .. `arena_pop` while
    /// lowering. Locals created at depth > 0 are arena-region-owned: the
    /// drop pass must not release them (the region frees them wholesale at
    /// pop; a post-pop release would be a use-after-free).
    pub(crate) region_depth: u32,
    /// One flag per compiler-inserted loop region. An explicit
    /// `runtime::collect_cycles()` inside such a loop is delayed until after
    /// its matching `arena_pop`, so the collector never inspects pointers
    /// owned by the region being torn down.
    pub(crate) deferred_auto_region_collections: Vec<bool>,
    /// One frame per lexical block currently being lowered; each frame holds
    /// that block's `defer`red expressions in registration order. Block-scoped
    /// `defer` (Swift/Zig semantics) emits a frame's expressions in LIFO order
    /// at every edge that leaves the block - normal fall-through, `return`
    /// (all frames), and `break`/`continue` (frames down to the loop's frame).
    /// Each expression carries the id its registration was given, unique
    /// within the body.
    pub(crate) defer_stack: Vec<Vec<(u64, gossamer_hir::HirExpr)>>,
    /// The id the next registered `defer` takes.
    pub(crate) next_defer_id: u64,
    /// The landing pads of a body that registers deferred expressions,
    /// `None` for every other body.
    pub(crate) unwind: Option<unwind::UnwindState>,
    /// Types with a hand-written `cmp` or `eq` that a comparison in this body
    /// reaches through a descriptor.
    pub(crate) declared_orders: std::cell::RefCell<Vec<Ty>>,
    /// The enums whose key layout is being described, innermost last, so a
    /// payload reaching one of them refers back to it.
    pub(crate) key_enclosing: std::cell::RefCell<Vec<Ty>>,
    /// The enums stored by value whose layout descriptors are being built,
    /// outermost first: one that comes up again inside itself has none.
    pub(crate) key_flat_enclosing: std::cell::RefCell<Vec<Ty>>,
    /// `(frame, expression)` positions in `defer_stack` running on the exit
    /// edge being lowered: they are no longer pending there.
    pub(crate) running_defers: Vec<(usize, usize)>,
    /// Nonzero while a landing pad's code is lowered.
    pub(crate) in_unwind_pad: u32,
}

/// A live loop context: where to jump on `break` vs. `continue`,
/// plus the optional result local that `break <expr>` writes into
/// before jumping. `None` for loops whose result is unused.
#[derive(Debug, Clone)]
pub(crate) struct LoopContext {
    pub(crate) continue_to: BlockId,
    pub(crate) break_to: BlockId,
    pub(crate) result: Option<Local>,
    /// Loop label (without the leading apostrophe), or `None` for an
    /// unlabelled loop. Labelled `break`/`continue` scan the stack
    /// from the innermost outward for a matching label.
    pub(crate) label: Option<String>,
    /// Set to `true` when a `break` targeting this loop is lowered.
    /// Used so `lower_loop` can return `None` for purely divergent
    /// loops (no `break` at all), preventing a spurious `RETURN`
    /// assign at function-tail positions.
    pub(crate) break_used: bool,
    /// `defer_stack` length at loop entry. `break`/`continue` run the defers
    /// in frames at indices `>= defer_depth` (the blocks inside the loop body)
    /// before jumping, but not the loop's enclosing frames.
    pub(crate) defer_depth: usize,
    /// The slot in `deferred_auto_region_collections` of the automatic arena
    /// region the loop's body runs in, when it was regioned. Every edge that
    /// leaves an iteration pops it.
    pub(crate) region: Option<usize>,
}

/// The runtime conversion a value of this integer type renders through: an
/// unsigned type reads its bits as a magnitude, so a value at or above 2^63
/// renders as itself rather than as a negative.
pub(crate) const fn int_to_str_symbol(int: gossamer_types::IntTy) -> &'static str {
    use gossamer_types::IntTy;
    match int {
        IntTy::U128 => "gos_rt_u128_to_str",
        IntTy::I128 => "gos_rt_i128_to_str",
        IntTy::U8 | IntTy::U16 | IntTy::U32 | IntTy::U64 | IntTy::Usize => "gos_rt_u64_to_str",
        IntTy::I8 | IntTy::I16 | IntTy::I32 | IntTy::I64 | IntTy::Isize => "gos_rt_i64_to_str",
    }
}

mod body_writes;
pub(crate) use body_writes::BodyWrites;
mod ctrl;
mod drop_box;
mod expr;
mod flat_enum;
mod intrinsic;
mod method_call;
pub(crate) use method_call::{ElemAbi, LazyElemFamily};
mod misc;
mod scope;
mod stdlib;
mod stmt;
pub(crate) use stmt::rename_local_in_block;
mod types;
pub(crate) mod unwind;

mod expr_call;

mod foreign;

mod expr_field;

mod expr_array;

mod stdlib_json;

mod stdlib_json_stream;

mod stdlib_free;

mod stdlib_binding;

mod method_call_dispatch;
