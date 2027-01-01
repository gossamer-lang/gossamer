//! Mid-level SSA-lite IR.
//! The MIR sits between HIR and native-code generation. Its CFG-
//! oriented shape matches what Cranelift and LLVM want to consume, so
//! can translate MIR directly without a second
//! lowering pass. Each function becomes a [`Body`] holding typed
//! locals, basic blocks, and a terminator per block.

#![forbid(unsafe_code)]

mod cleanup;
pub mod compile_threads;
mod const_tables;
mod dce;
mod escape;
pub mod exclusive_refs;
mod ir;
mod lower;
mod monomorph;
mod opt;
mod ownership;
pub mod preempt;
pub mod rc_verify;
pub mod remarks;
pub mod uniqueness;
pub mod unwind_releases;
pub mod verify;

pub use cleanup::{
    CleanupEntry, CleanupPlan, DropAt, HEAP_ALLOCATOR_PAIRS, plan as plan_cleanup,
    plan_with_summary as plan_cleanup_with_summary,
};
pub use const_tables::constant_table_locals;
pub use dce::{PruneReport, Scope, concrete_bodies_under, prune_scoped, prune_unreachable};
pub use escape::{
    CaptureSummary, EscapeSet, analyse as analyse_escape,
    analyse_with_summary as analyse_escape_with_summary, build_capture_summary,
};
pub use gossamer_hir::{FFI_EXPORTS_FN, LIFTED_CLOSURE_PREFIX, STATIC_INIT_FN};
pub use ir::{
    AggregateKind, AssertMessage, BasicBlock, BinOp, BlockId, Body, ConstValue, F64MathIntrinsic,
    ForeignCall, ForeignCallback, ForeignParam, ForeignStatic, InlineChain, InlineFrame,
    IteratorAdapterKind, IteratorOwnership, IteratorSourceKind, Local, LocalDecl, Operand, Place,
    Projection, RawIntrinsic, RawIntrinsicArity, Rvalue, Statement, StatementKind, StaticRef,
    Terminator, UnOp, export_symbols, foreign_params, local_is_uint_cast,
};
pub use lower::builder::unwind::{
    CLEANUP_PAD_ARM, NOTE_PAD_ARM, UNWIND_PROBE_NAME, UNWIND_REGION_NAME, UnwindPads,
    statement_locals,
};
pub use lower::helpers::effects::{
    FnEffects, ParamEffects, ProgramEffects, collect_program_effects,
};
pub use lower::helpers::escape::{ParamShare, ShareSummaries, collect_shareable_params};
pub use lower::helpers::{
    AggregateOwnershipField, aggregate_ownership_fields, is_option_slot_holder,
    option_slot_helpers, value_ownership_fields,
};
pub use lower::{is_content_eq_helper, is_payload_view, map_value_owner_marker};
pub use lower::{lower_program, mangle_callable_shape};
pub use monomorph::{
    Template, bind_template_params, check_generic_layouts, drop_library_templates, mangled_name,
    method_instance_names, method_mangled_name, monomorphise, report_name, subst_param_ty,
    template_of,
};
pub use opt::{
    UniquenessReport, carrier_payload_views, const_branch_elim, const_fold, const_value_of,
    copy_propagate, dead_block_sweep, dead_store_elim, enable_uniqueness_report, inline_general,
    inline_small_callees, inline_trivial_wrappers, optimise, optimise_all_with_effects,
    optimise_debug, optimise_for_jit, optimise_for_jit_with_effects, optimise_with_effects,
    params_only_passed_on, propagate_entry_bounds, remove_dead_zero_stores, report_bounds_sites,
    share_exit_tails, statement_count,
};
pub use unwind_releases::{UNWIND_RELEASES_NAME, add_unwind_releases};

/// Whether any of `bodies` calls a `[rust-bindings]` item, which a native
/// entry point then initialises before `main` runs.
#[must_use]
pub fn calls_bindings(bodies: &[Body]) -> bool {
    bodies.iter().any(|body| {
        body.blocks.iter().any(|block| {
            matches!(
                &block.terminator,
                Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(name)),
                    ..
                } if name.starts_with("gos_binding_")
            )
        })
    })
}
