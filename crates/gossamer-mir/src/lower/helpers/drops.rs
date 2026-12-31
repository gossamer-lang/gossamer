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
#![allow(clippy::needless_borrows_for_generic_args)]
#![allow(clippy::let_and_return)]
#![allow(clippy::needless_collect)]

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

/// Inserts balanced `gos_rt_rc_retain` / `gos_rt_rc_release` calls for
/// reference-counted heap values so the compiled tier matches the
/// interpreter tier's `Arc` clone/drop semantics. This is the sound RC
/// model: the strong count always equals the number of live references,
/// so aliasing (`let b = a; let c = a`), returning a borrowed argument,
/// storing into a struct, etc. are all handled by the counts - there is
/// no fragile move/escape/ownership inference to get wrong.
///
/// Acquisitions (`+1`, emit a retain at the site) - any operation that
/// creates a new reference to an RC value:
/// - `to = Copy(from)` (binding/assignment, including into the return
///   slot - that mints the caller's reference),
/// - `gos_store(obj, off, val)` (the heap object gains a child reference;
///   freed transitively when the object's refcount hits zero),
/// - an aggregate operand / `Repeat` element (the struct/tuple/array
///   gains a reference),
/// - a consuming container/channel call argument.
///
/// Releases (`-1`): every RC-managed local that is neither a parameter
/// nor the return slot, at every return and before every reassignment.
/// Such locals are zeroed at entry so each release is null-safe on any
/// path. Parameters are borrowed (the caller owns and releases them) and
/// the return slot is transferred to the caller, so neither is released
/// here - and because every new reference retains, this is balanced with
/// no callee-signature analysis.
/// How one heap-managed field of a by-value aggregate is retained/released
/// at its owner's copy/death. Selects the runtime helper pair so a `Vec` /
/// `[T]` field (no RC header, routed through the vec allocator's own count)
/// is never handed to `gos_rt_rc_release` (which would read a nonexistent
/// header and corrupt the heap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FieldRcKind {
    /// A `String` / boxed-enum / RC-node field: `gos_rt_rc_retain` /
    /// `gos_rt_rc_release`.
    Rc,
    /// A `Weak<T>` field: `gos_rt_rc_weak_retain` / `gos_rt_rc_weak_release`.
    Weak,
    /// A `Vec<T>` / `[T]` field: `gos_rt_vec_retain` / `gos_rt_vec_free`.
    Vec,
    /// A `Map` field. A `GosMap` has no reference count, so the field is its
    /// map's sole owner: a copy takes a clone of its own
    /// (`gos_rt_map_field_clone`), and a death or overwrite frees through
    /// `gos_rt_map_field_release`, which nulls the slot so a release booked
    /// on more than one exit edge stays a no-op. Both take the FIELD's
    /// address rather than the map word.
    Map,
    /// A boxed JSON view, cloned into each aggregate's field storage.
    Json,
    /// A `Set` / `BTreeSet` field, owned the way a [`FieldRcKind::Map`] field
    /// is: a `GosSet` carries no reference count either.
    Set,
    /// A `Deque` / `Queue` / `Stack` field. The three share the `GosDeque`
    /// header, which carries no reference count.
    Deque,
    /// A `MinHeap` / `MaxHeap` field. A heap IS a `GosVec`, but its push and
    /// pop write the store in place rather than through a copy-on-write, so a
    /// copy takes a store of its own rather than a share of the same one.
    Heap,
    /// An `Option` / `Result` field an arm of which holds a heap payload the
    /// carrier owns: `gos_rt_result_payload_retain` /
    /// `gos_rt_result_payload_release` on the carrier's words, with the
    /// payload kind of each arm (`1` a `String`, `2` a `Vec`, `4` an
    /// `errors::Error` cell, `0` nothing).
    Carrier { ok: u8, err: u8 },
    /// An `Iterator` field: a share of the lazy handle, which every holder
    /// advances as one cursor (`gos_rt_lazy_iter_retain_i64` /
    /// `gos_rt_lazy_iter_drop_i64`).
    Iter,
    /// An `Iterator` field on the pair state `zip` and `enumerate` build.
    IterPair,
}

impl FieldRcKind {
    /// The `(retain, release)` helper pair for a field whose container carries
    /// no reference count of its own, or `None` for a reference-counted one.
    ///
    /// "Retain" is a clone for these: a share of one container is a copy of
    /// its storage, since nothing counts holders. Both helpers take the
    /// FIELD's address and write the slot back.
    /// The `(retain, release)` helper pair for one field of this kind.
    pub(crate) const fn helpers(self) -> (&'static str, &'static str) {
        match self.value_container_helpers() {
            Some(pair) => pair,
            None => match self {
                Self::Weak => ("gos_rt_rc_weak_retain", "gos_rt_rc_weak_release"),
                Self::Vec => ("gos_rt_vec_retain", "gos_rt_vec_free"),
                Self::Carrier { .. } => (
                    "gos_rt_result_payload_retain",
                    "gos_rt_result_payload_release",
                ),
                Self::Iter => ("gos_rt_lazy_iter_retain_i64", "gos_rt_lazy_iter_drop_i64"),
                Self::IterPair => (
                    "gos_rt_lazy_iter_retain_pair_i64",
                    "gos_rt_lazy_iter_drop_pair_i64",
                ),
                _ => ("gos_rt_rc_retain", "gos_rt_rc_release"),
            },
        }
    }

    pub(crate) const fn value_container_helpers(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Map => Some(("gos_rt_map_field_clone", "gos_rt_map_field_release")),
            Self::Json => Some(("gos_rt_json_field_clone", "gos_rt_json_field_release")),
            Self::Set => Some(("gos_rt_set_field_clone", "gos_rt_set_field_release")),
            Self::Deque => Some(("gos_rt_deque_field_clone", "gos_rt_deque_field_release")),
            Self::Heap => Some(("gos_rt_bheap_field_clone", "gos_rt_bheap_field_release")),
            Self::Rc
            | Self::Weak
            | Self::Vec
            | Self::Carrier { .. }
            | Self::Iter
            | Self::IterPair => None,
        }
    }

    /// True when a share of this field is a copy of its storage rather than a
    /// count on shared storage.
    pub(crate) const fn is_value_container(self) -> bool {
        self.value_container_helpers().is_some()
    }
}

/// Whether the statement after `stmts[at]` empties `local`'s carrier, which
/// is how a carrier that handed its payload's share on is left.
fn emptied_right_after(stmts: &[Statement], at: usize, local: Local) -> bool {
    empties_carrier(stmts.get(at + 1), local)
}

/// Whether `stmt` is `local = None`.
fn empties_carrier(stmt: Option<&Statement>, local: Local) -> bool {
    matches!(
        stmt.map(|stmt| &stmt.kind),
        Some(StatementKind::Assign {
            place,
            rvalue: Rvalue::CallIntrinsic { name: "gos_rt_result_new", args },
        }) if place.projection.is_empty()
            && place.local == local
            && matches!(
                args.as_slice(),
                [Operand::Const(ConstValue::Int(1)), Operand::Const(ConstValue::Int(0))]
            )
    )
}

/// One field-level retain/release in the by-value-aggregate teardown:
/// `(is_retain, aggregate_local, field_projection_path, kind)`. The path is
/// the chain of field indices from the aggregate local down to the heap
/// slot - one element for a direct field, more for a field nested inside a
/// by-value sub-struct or tuple.
type FieldGap = (bool, Local, Vec<u32>, FieldRcKind);

/// Heap-managed field projection paths of one by-value aggregate local:
/// each `(field_projection_path, kind)`.
type AggFieldPaths = Vec<(Vec<u32>, FieldRcKind)>;

/// Heap-managed field projection paths within a by-value aggregate, each
/// paired with the runtime helper family that frees it. Recurses through
/// by-value struct, tuple, and fixed-array fields, so an `Outer { inner: Inner { s:
/// String } }` releases `inner.s` when `Outer` dies; a non-recursive walk
/// left the nested `String` retained forever. `Vec` / `[T]` fields are
/// included with [`FieldRcKind::Vec`] so a struct's backing vector is freed
/// through `gos_rt_vec_free` when the struct dies (a stack-value aggregate
/// has no other teardown that reaches its vec field). Sentinel / inline-enum
/// ADTs are excluded (their own teardown frees them), and the whole sentinel
/// range (`u32::MAX - 16 ..`) is skipped because those ADTs lower to opaque
/// one-slot handles whose declared field lists do not describe the alloca.
/// Shared with the struct-literal `..base` retain (`expr_field.rs`) so retain
/// and release recurse in lockstep and a nested shared field is freed exactly
/// once.
/// True for the string-accumulator helpers that take ownership of their first
/// argument and return the accumulator to store back.
///
/// Each of these frees or reuses the old buffer itself and hands back the
/// current one, so `s = f(s, ..)` is a move, not a fresh value beside a live
/// old one. Two consequences, and both must hold for every name here: the
/// result must not be retained (an extra count forces the copy-on-write path,
/// making an append loop quadratic), and the destination must not be released
/// (the callee already owns the old buffer, so the release lands on the buffer
/// the call just returned - a use-after-free that then corrupts the owner
/// prefix a later append reads).
///
/// The two rules above are applied at different points in this pass, and this
/// predicate is what keeps them describing the same set of calls.
fn is_self_consuming_append(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_str_concat_drop_a"
            | "gos_rt_str_append_i64"
            | "gos_rt_str_append_u64"
            | "gos_rt_str_append_bool"
            | "gos_rt_str_append_f64"
            | "gos_rt_str_append_bytes"
            | "gos_rt_str_push_substring"
            | "gos_rt_str_push_char"
            | "gos_rt_str_push_byte"
            | "gos_rt_str_clear"
            | "gos_rt_str_truncate"
            // Appends through `gos_rt_str_append_bytes` and answers the
            // accumulator in the carrier's payload.
            | "gos_rt_str_push_utf8"
            | "gos_rt_str_push_json_quoted"
    )
}

/// The type a place of type `ty` projects through: the referent for a
/// `&`/`&mut`, and `ty` itself otherwise. A field projection reads the same
/// field either way, so a rule keyed on the aggregate's fields resolves the
/// base through this.
fn pointee_of(tcx: &TyCtxt, ty: Ty) -> Ty {
    match tcx.kind_of(ty) {
        gossamer_types::TyKind::Ref { inner, .. } => *inner,
        _ => ty,
    }
}

/// Per-local: whether a container this frame constructed keeps a reference of
/// its own after being written into an aggregate the frame then returns.
///
/// Three references exist for `fn f() -> (i64, Vec<i64>) { (i, #[..]) }`: the
/// constructor's, the one the `Rvalue::Aggregate` retain mints for the tuple
/// local, and the one the return copy mints for the caller. The frame gives
/// up the tuple local's at the return-site field free, and the caller owns
/// the third - so the constructor's is the frame's to release, and treating
/// the operand as moved into the aggregate instead leaves it with nothing to
/// free it. A builder called in a loop then grows without bound.
///
/// The claim needs BOTH halves of that exchange visible, so it is only made
/// for an aggregate copied into the return slot. An aggregate handed to a
/// container instead - `Map::from([(k, #[..])])` - is stored by taking the
/// share it already holds rather than minting one, and adding a release here
/// would free a buffer the container still reads.
///
/// It also needs that construction to be the container's ONLY escape. An
/// in-place append writes through the container without taking a share of it
/// and does not count; a bare copy, a reference, a consuming call, or a store
/// into a heap slot each hand the pointer somewhere this frame cannot see.
fn aggregates_minting_their_own_share(
    body: &Body,
    tcx: &TyCtxt,
    user_fn_names: &std::collections::HashSet<String>,
) -> Vec<bool> {
    use gossamer_types::TyKind;
    let n = body.locals.len();
    // Per container local: the aggregates it was written into, and whether
    // anything else could be holding its pointer.
    let mut carriers: Vec<Vec<Local>> = vec![Vec::new(); n];
    let mut escapes_elsewhere = vec![false; n];
    let mut returned = vec![false; n];
    // `(reference, referent)` for each whole-local reference taken.
    let mut ref_sources: Vec<(Local, Local)> = Vec::new();
    // `(copy, source)` for each whole-local bare copy.
    let mut copy_aliases: Vec<(Local, Local)> = Vec::new();
    // Locals read anywhere other than as a call argument.
    let mut read_beyond_calls = vec![false; n];
    fn note_read(op: &Operand, reads: &mut [bool]) {
        if let Operand::Copy(p) = op
            && let Some(slot) = reads.get_mut(p.local.0 as usize)
        {
            *slot = true;
        }
    }
    for block in &body.blocks {
        for stmt in &block.stmts {
            let reads = &mut read_beyond_calls;
            let mut note = |op: &Operand| note_read(op, reads);
            match &stmt.kind {
                StatementKind::Assign { place, rvalue } => {
                    if !place.projection.is_empty() {
                        note(&Operand::Copy(Place::local(place.local)));
                    }
                    match rvalue {
                        Rvalue::Use(op)
                        | Rvalue::UnaryOp { operand: op, .. }
                        | Rvalue::Cast { operand: op, .. }
                        | Rvalue::Repeat { value: op, .. } => note(op),
                        Rvalue::BinaryOp { lhs, rhs, .. } => {
                            note(lhs);
                            note(rhs);
                        }
                        Rvalue::Aggregate { operands, .. } => operands.iter().for_each(&mut note),
                        Rvalue::CallIntrinsic { args, .. } => args.iter().for_each(&mut note),
                        Rvalue::Ref { place: p, .. } | Rvalue::Len(p) => {
                            note(&Operand::Copy(Place::local(p.local)));
                        }
                        Rvalue::StaticLoad(_) => {}
                    }
                }
                StatementKind::StaticStore { value, .. } => note(value),
                _ => {}
            }
        }
        match &block.terminator {
            Terminator::Call { callee, .. } => {
                if let Operand::Copy(p) = callee
                    && (p.local.0 as usize) < n
                {
                    read_beyond_calls[p.local.0 as usize] = true;
                }
            }
            Terminator::Drop { place, .. }
            | Terminator::SwitchInt {
                discriminant: Operand::Copy(place),
                ..
            } if (place.local.0 as usize) < n => {
                read_beyond_calls[place.local.0 as usize] = true;
            }
            _ => {}
        }
    }
    // An iterator handle is minted a share by the aggregate exactly as a
    // sequence is.
    let container = |l: Local| -> bool {
        body.locals.get(l.0 as usize).is_some_and(|decl| {
            !decl.region
                && matches!(
                    tcx.kind_of(decl.ty),
                    TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Iterator(_)
                )
        })
    };
    let note_escape = |op: &Operand, escapes: &mut Vec<bool>| {
        if let Operand::Copy(p) = op
            && p.projection.is_empty()
            && (p.local.0 as usize) < escapes.len()
        {
            escapes[p.local.0 as usize] = true;
        }
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                if let StatementKind::StaticStore { value, .. } = &stmt.kind {
                    note_escape(value, &mut escapes_elsewhere);
                }
                continue;
            };
            if let Rvalue::Use(Operand::Copy(src)) = rvalue
                && place.local == Local::RETURN
                && place.projection.is_empty()
                && src.projection.is_empty()
                && (src.local.0 as usize) < n
            {
                returned[src.local.0 as usize] = true;
            }
            match rvalue {
                Rvalue::Aggregate { operands, .. } => {
                    for op in operands {
                        if let Operand::Copy(p) = op
                            && p.projection.is_empty()
                            && (p.local.0 as usize) < n
                        {
                            if place.projection.is_empty() {
                                carriers[p.local.0 as usize].push(place.local);
                            } else {
                                escapes_elsewhere[p.local.0 as usize] = true;
                            }
                        }
                    }
                }
                Rvalue::Use(Operand::Copy(src))
                    if src.projection.is_empty()
                        && place.projection.is_empty()
                        && place.local != Local::RETURN
                        && (src.local.0 as usize) < n
                        && (place.local.0 as usize) < n =>
                {
                    copy_aliases.push((place.local, src.local));
                }
                Rvalue::Use(op) | Rvalue::Cast { operand: op, .. } => {
                    note_escape(op, &mut escapes_elsewhere);
                }
                Rvalue::Repeat { value, .. } => note_escape(value, &mut escapes_elsewhere),
                Rvalue::CallIntrinsic { name, args } => {
                    // Tagging a container's element layout, settling its
                    // storage in place, or reading it keeps no pointer to it.
                    let borrows_first = reads_container_only(name)
                        || matches!(
                            *name,
                            "gos_rt_vec_set_slot_children"
                                | "gos_rt_vec_set_elem_meta"
                                | "gos_rt_vec_share_elements"
                                | "gos_rt_vec_mark_rc_elems"
                                | "gos_rt_vec_mark_str_elems"
                                | "gos_rt_vec_mark_json_elems"
                                | "gos_rt_vec_mark_map_elems"
                                | "gos_rt_vec_mark_vec_elems"
                                | "gos_rt_vec_mark_weak_elems"
                                | "gos_rt_vec_mark_signed_elems"
                                | "gos_rt_vec_settle_narrow"
                                | "gos_rt_vec_unshare"
                        );
                    for (idx, op) in args.iter().enumerate() {
                        if !(borrows_first && idx == 0) {
                            note_escape(op, &mut escapes_elsewhere);
                        }
                    }
                }
                Rvalue::Ref { place: p, .. } => {
                    if (p.local.0 as usize) < n {
                        if p.projection.is_empty() && place.projection.is_empty() {
                            ref_sources.push((place.local, p.local));
                        } else {
                            escapes_elsewhere[p.local.0 as usize] = true;
                        }
                    }
                }
                Rvalue::UnaryOp { .. }
                | Rvalue::BinaryOp { .. }
                | Rvalue::Len(_)
                | Rvalue::StaticLoad(_) => {}
            }
        }
        match &block.terminator {
            Terminator::Call { callee, args, .. } => {
                note_escape(callee, &mut escapes_elsewhere);
                // An in-place append writes through the container and a read
                // looks at it; neither keeps its pointer past the call.
                let in_place = matches!(
                    callee,
                    Operand::Const(ConstValue::Str(name))
                        if appends_through_container(name.as_str())
                            || reads_container_only(name.as_str())
                            || json::borrows_vec_receiver(name.as_str())
                );
                // A program function borrows its arguments for the call and
                // takes a share of any it keeps.
                if matches!(callee, Operand::FnRef { .. })
                    || matches!(callee, Operand::Const(ConstValue::Str(name)) if user_fn_names.contains(name))
                {
                    continue;
                }
                if matches!(callee, Operand::Const(ConstValue::Str(name)) if reads_arguments_only(name))
                {
                    continue;
                }
                for (idx, op) in args.iter().enumerate() {
                    if in_place && idx == 0 {
                        continue;
                    }
                    note_escape(op, &mut escapes_elsewhere);
                }
            }
            Terminator::Drop { place, .. } if (place.local.0 as usize) < n => {
                escapes_elsewhere[place.local.0 as usize] = true;
            }
            _ => {}
        }
    }
    // A reference handed only to calls names the container for the call's
    // duration: no parameter outlives its call, so nothing keeps it past the
    // frame. Any other use of the reference lets the pointer travel.
    for &(reference, referent) in &ref_sources {
        if read_beyond_calls[reference.0 as usize] {
            escapes_elsewhere[referent.0 as usize] = true;
        }
    }
    // A bare copy names the same container. It keeps the pointer only where
    // the copy itself does: read other than by a call, or handed to a call
    // that may hold on to it. Followed to a fixed point, since a copy of a
    // copy escapes through the last one.
    loop {
        let mut changed = false;
        for &(copy, source) in &copy_aliases {
            let (c, s) = (copy.0 as usize, source.0 as usize);
            if (escapes_elsewhere[c] || read_beyond_calls[c] || !carriers[c].is_empty())
                && !escapes_elsewhere[s]
            {
                escapes_elsewhere[s] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // An aggregate takes a reference per slot, unconditionally: the retain for
    // a `Vec` operand of an `Rvalue::Aggregate` is minted whatever becomes of
    // the aggregate afterwards (see the `Rvalue::Aggregate` arm of the
    // retain-site walk). So a container written into one keeps a share of its
    // own, and the frame is who gives that back - whether the aggregate is
    // returned, pushed into a container, or dropped where it stands.
    //
    // `returned` still decides nothing here, but it stays computed: the caller
    // pairs this with `moved_into_return`, which is the case where the local's
    // own share does leave with the value.
    let _ = &returned;
    let mut minted: Vec<bool> = (0..n)
        .map(|i| {
            container(Local(u32::try_from(i).unwrap_or(0)))
                && !escapes_elsewhere[i]
                && !carriers[i].is_empty()
        })
        .collect();
    // A bare copy names the value its source built, so an aggregate minting a
    // share of the copy leaves the source's own share with the frame too.
    loop {
        let mut changed = false;
        for &(copy, source) in &copy_aliases {
            let (c, s) = (copy.0 as usize, source.0 as usize);
            if minted[c] && !minted[s] && container(source) {
                minted[s] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    minted
}

/// Runtime calls that read the container they are handed as their first
/// argument and keep no pointer to it once they return.
fn reads_container_only(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_len"
            | "gos_rt_len_is_zero"
            | "gos_rt_vec_clone"
            | "gos_rt_vec_clone_field"
            | "gos_rt_vec_len"
            | "gos_rt_vec_get_i64"
            | "gos_rt_vec_get_i64_unchecked"
            | "gos_rt_vec_get_i128"
            | "gos_rt_vec_get_opt"
            | "gos_rt_vec_get_ptr"
            | "gos_rt_vec_get_ptr_unchecked"
            | "gos_rt_vec_contains_i64"
            | "gos_rt_vec_contains_str"
    )
}

/// Whether a runtime call only reads its arguments and answers a number: a
/// checksum or hash over bytes keeps no pointer to anything it is handed.
fn reads_arguments_only(name: &str) -> bool {
    name.starts_with("gos_rt_hash_")
}

/// Whether a call hands its element views to a program function that only
/// borrows them for the call.
///
/// A Gossamer callee copies a by-value aggregate parameter into its own frame
/// and books whatever share it keeps, so an element read in place stays valid
/// across the call as long as nothing the call is given can write the
/// container while the callee runs: no argument is a reference or a callable.
/// An element pointer is the view itself, not such a reference; the front end
/// refuses a call that reads an element by value beside a `&mut` of its
/// container (GT0043). A view into a static's vector is never lent: any callee
/// can reach that vector through the static.
fn lends_views_to_program_fn(
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
    callee: &Operand,
    args: &[Operand],
    get_ptr_dest: &[bool],
    static_view: &[bool],
) -> bool {
    let program_fn = match callee {
        Operand::FnRef { .. } => true,
        Operand::Const(ConstValue::Str(name)) => {
            !name.starts_with("gos_rt_") && name != "gos_load" && name != "gos_store"
        }
        _ => false,
    };
    program_fn
        && args.iter().all(|arg| {
            let Operand::Copy(place) = arg else {
                return true;
            };
            if static_view
                .get(place.local.0 as usize)
                .copied()
                .unwrap_or(false)
            {
                return false;
            }
            (place.projection.is_empty()
                && get_ptr_dest
                    .get(place.local.0 as usize)
                    .copied()
                    .unwrap_or(false))
                || !matches!(
                    tcx.kind_of(body.local_ty(place.local)),
                    gossamer_types::TyKind::Ref { .. }
                        | gossamer_types::TyKind::FnDef { .. }
                        | gossamer_types::TyKind::FnPtr(_)
                        | gossamer_types::TyKind::FnTrait(_)
                        | gossamer_types::TyKind::Closure { .. }
                )
        })
}

/// Per local, whether it is an element view in `borrow` that some path reads
/// after a write to the storage of the vector it views.
///
/// The vector's family is the vector, every element address read out of it,
/// and every local defined by a copy of a family member or of a part of one
/// (a field's table handle). A write is a store into a projection of a family
/// member, a reference taken to one, a new value given to the vector, or a
/// family member handed to a program function as `&mut` or to a runtime helper
/// that is not a reader or a count helper.
pub(super) fn views_written_before_read(
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
    callees: &crate::opt::CalleeParams,
    borrow: &[bool],
) -> Vec<bool> {
    let n_locals = body.locals.len();
    // Every load of one static names the same storage, so each load stands
    // for the first one: a write through any of them reaches a view read out
    // of another.
    let mut static_root: Vec<Option<usize>> = vec![None; n_locals];
    let mut first_load: HashMap<&str, usize> = HashMap::new();
    for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
        if let StatementKind::Assign {
            place,
            rvalue: Rvalue::StaticLoad(static_ref),
        } = &stmt.kind
            && place.projection.is_empty()
            && (place.local.0 as usize) < n_locals
        {
            let local = place.local.0 as usize;
            static_root[local] = Some(
                *first_load
                    .entry(static_ref.symbol.as_str())
                    .or_insert(local),
            );
        }
    }
    let root = |local: usize| static_root[local].unwrap_or(local);
    let mut container: Vec<Option<usize>> = vec![None; n_locals];
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
            && matches!(
                name.as_str(),
                "gos_rt_vec_get_ptr"
                    | "gos_rt_vec_get_ptr_unchecked"
                    | "gos_rt_vec_get_i128"
                    | "gos_rt_vec_get_i64"
                    | "gos_rt_vec_get_i64_unchecked"
            )
            && destination.projection.is_empty()
            && let Some(Operand::Copy(vec)) = args.first()
            && (vec.local.0 as usize) < n_locals
            && (destination.local.0 as usize) < n_locals
        {
            let vec_root = root(vec.local.0 as usize);
            container[destination.local.0 as usize] = Some(vec_root);
            container[vec.local.0 as usize].get_or_insert(vec_root);
        }
    }
    if container.iter().all(Option::is_none) {
        return vec![false; n_locals];
    }
    let viewed: std::collections::HashSet<usize> = container.iter().flatten().copied().collect();
    for (local, static_root) in static_root.iter().enumerate() {
        if let Some(first) = *static_root
            && viewed.contains(&first)
        {
            container[local].get_or_insert(first);
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            let src = match rvalue {
                Rvalue::Use(Operand::Copy(src)) => src,
                Rvalue::BinaryOp {
                    op: BinOp::Add,
                    lhs: Operand::Copy(src),
                    rhs: Operand::Const(ConstValue::Int(_)),
                } => src,
                _ => continue,
            };
            let (d, s) = (place.local.0 as usize, src.local.0 as usize);
            if place.projection.is_empty()
                && d < n_locals
                && s < n_locals
                && container[d].is_none()
                && let Some(c) = container[s]
            {
                container[d] = Some(c);
                changed = true;
            }
        }
    }
    let family = |op: &Operand| match op {
        Operand::Copy(p) => container.get(p.local.0 as usize).copied().flatten(),
        _ => None,
    };
    let mut writes: Vec<(usize, usize, usize)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if !place.projection.is_empty()
                && let Some(c) = family(&Operand::Copy(Place::local(place.local)))
            {
                writes.push((c, bi, si));
            }
            if place.projection.is_empty() && viewed.contains(&(place.local.0 as usize)) {
                writes.push((place.local.0 as usize, bi, si));
            }
            match rvalue {
                Rvalue::Ref { place: r, .. } => {
                    if let Some(c) = family(&Operand::Copy(r.clone())) {
                        writes.push((c, bi, si));
                    }
                }
                Rvalue::CallIntrinsic { name, args } if !helper_only_reads(name) => {
                    for c in args.iter().filter_map(family) {
                        writes.push((c, bi, si));
                    }
                }
                // The vector's own release at the end of its scope frees the
                // elements, so a view read later needs its own value.
                Rvalue::CallIntrinsic { name, args }
                    if *name == RELEASE_BINDING_MARKER || *name == RELEASE_TEMP_MARKER =>
                {
                    if let Some(Operand::Copy(released)) = args.first()
                        && let Some(c) = family(&args[0])
                        && c == released.local.0 as usize
                    {
                        writes.push((c, bi, si));
                    }
                }
                _ => {}
            }
        }
        let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = &block.terminator
        else {
            continue;
        };
        let at = block.stmts.len();
        if destination.projection.is_empty() && viewed.contains(&(destination.local.0 as usize)) {
            writes.push((destination.local.0 as usize, bi, at));
        }
        for (index, arg) in args.iter().enumerate() {
            let written = match callee {
                Operand::Const(ConstValue::Str(name)) if !callees.is_program_fn(name) => {
                    !helper_only_reads(name)
                }
                _ => callees.may_write(body, tcx, callee, index),
            };
            if written && let Some(c) = family(arg) {
                writes.push((c, bi, at));
            }
        }
    }
    let mut out = vec![false; n_locals];
    for (view, flag) in out.iter_mut().enumerate() {
        let Some(c) = container[view] else { continue };
        if !borrow.get(view).copied().unwrap_or(false) || view == c {
            continue;
        }
        let local = Local(u32::try_from(view).expect("local index"));
        *flag = writes
            .iter()
            .any(|&(wc, bi, si)| wc == c && holder_copies::read_after(body, local, bi, si));
    }
    out
}

/// Whether the runtime helper `name` only reads the storage its arguments
/// name, or only counts a holder of it: a length, an element or entry read, a
/// membership test, a comparison, a hash, rendering, or a copy of it.
fn helper_only_reads(name: &str) -> bool {
    if reads_container_only(name) || is_count_helper_name(name) {
        return true;
    }
    const WRITE_PARTS: [&str; 14] = [
        "insert",
        "push",
        "pop",
        "remove",
        "set_",
        "clear",
        "sort",
        "retain",
        "extend",
        "append",
        "field_clone",
        "swap",
        "truncate",
        "_inc",
    ];
    const READ_PARTS: [&str; 16] = [
        "_len",
        "_get",
        "_contains",
        "_is_empty",
        "_eq",
        "_cmp",
        "_hash",
        "_fmt",
        "_display",
        "_debug",
        "_to_string",
        "_clone",
        "_print",
        "_first",
        "_last",
        "_keys",
    ];
    if WRITE_PARTS.iter().any(|part| name.contains(part)) {
        return false;
    }
    name == "__concat"
        || name.starts_with("__fmt")
        || READ_PARTS.iter().any(|part| name.contains(part))
}

/// Whether `name` is a reference-count or teardown helper, which accounts for
/// a holder rather than reading or writing what it holds.
fn is_count_helper_name(name: &str) -> bool {
    name.ends_with("_retain")
        || name.ends_with("_release")
        || name.ends_with("_free")
        || name.contains("_retain_")
        || name.contains("_release_")
        || name.contains("_free_")
}

/// Locals a call terminator answers into.
fn call_destinations(body: &Body) -> Vec<bool> {
    let mut out = vec![false; body.locals.len()];
    for block in &body.blocks {
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < out.len()
        {
            out[destination.local.0 as usize] = true;
        }
    }
    out
}

/// Whether `src` goes on holding the value container it names after an
/// aggregate is built from it: a call's answer, which the frame frees, or a
/// by-value parameter, which the caller frees, a plain copy of either, or a
/// value read out of a place that keeps it.
fn container_source_keeps_own(tcx: &TyCtxt, body: &Body, src: Local, call_dest: &[bool]) -> bool {
    copy_chain(&sole_copy_sources(body), src).any(|local| {
        let s = local.0 as usize;
        call_dest.get(s).copied().unwrap_or(false) || (1..=body.arity as usize).contains(&s)
    }) || read_out_of_a_holder(body, tcx, src)
}

/// Whether `local` holds a value read out of a field, an element, or a
/// captured variable, whose holder still owns it.
fn read_out_of_a_holder(body: &Body, tcx: &TyCtxt, local: Local) -> bool {
    matches!(
        holder_copies::stored_origin(body, tcx, local).0,
        holder_copies::StoredOrigin::Place | holder_copies::StoredOrigin::Captured
    )
}

/// Whether slot `idx` of the aggregate built into `dest` takes a value
/// container of its own from `src`. A container with no reference count
/// cannot have two owners, so a source that keeps its own hands the slot a
/// clone, and the aggregate's field release frees only that clone.
fn aggregate_slot_takes_own_container(
    tcx: &TyCtxt,
    body: &Body,
    dest: &Place,
    idx: usize,
    src: &Place,
    call_dest: &[bool],
) -> bool {
    if !dest.projection.is_empty()
        || !src.projection.is_empty()
        || !container_source_keeps_own(tcx, body, src.local, call_dest)
    {
        return false;
    }
    let Some(decl) = body.locals.get(dest.local.0 as usize) else {
        return false;
    };
    let path = [u32::try_from(idx).unwrap_or(u32::MAX)];
    aggregate_rc_field_paths(tcx, decl.ty)
        .iter()
        .any(|(fp, kind)| fp.as_slice() == path && kind.is_value_container())
}

/// Whether `ty` is a table: a `Map`, `Set`, deque, or heap, each reached
/// through a handle that carries no count of its holders.
pub(crate) fn is_table_ty(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(tcx.kind_of(ty), gossamer_types::TyKind::HashMap { .. })
        || slots::handle_container(tcx, ty).is_some()
}

/// Metadata can also be registered for a scalar container while lowering
/// another context. Only addressed values actually carry counted copy blobs.
fn has_counted_blob_meta(tcx: &TyCtxt, ty: Ty) -> bool {
    // A payload enum, a handle, or a callable is a counted node of its own,
    // never a copy of its words, whatever layout its fields register.
    tcx.elem_is_addressed_aggregate(ty)
        && tcx.aggr_copy_meta(ty).is_some()
        && !tcx.is_counted_node(ty)
}

/// Per local, whether it is one of the body's lent comparison slots (see
/// [`Body::lent_slots`]), which own nothing their words name.
pub(crate) fn lent_slot_flags(body: &Body) -> Vec<bool> {
    let mut flags = vec![false; body.locals.len()];
    for local in &body.lent_slots {
        if let Some(flag) = flags.get_mut(local.0 as usize) {
            *flag = true;
        }
    }
    flags
}

/// Whether `ty` is an `Option` / `Result` whose payload on either side is an
/// aggregate kept in a counted copy blob. A holder of one owns a share of that
/// blob through `gos_rt_option_slot_retain` / `gos_rt_option_slot_release`.
pub fn is_option_slot_holder(tcx: &TyCtxt, ty: Ty) -> bool {
    match tcx.kind_of(ty) {
        gossamer_types::TyKind::Adt { def, substs }
            if def.local == u32::MAX || def.local == u32::MAX - 1 =>
        {
            substs
                .types()
                .iter()
                .take(2)
                .any(|p| has_counted_blob_meta(tcx, *p))
        }
        _ => false,
    }
}

/// Whether the `Some` / `Ok` and the `None` / `Err` payload of the carrier
/// `ty`, or of the carrier it refers to, may be read as a copy blob: one that
/// is, or the zero word of a `None`. `None` when `ty` is no carrier.
fn blob_arms(tcx: &TyCtxt, ty: Ty) -> Option<(bool, bool)> {
    match tcx.kind_of(ty) {
        gossamer_types::TyKind::Ref { inner, .. } => blob_arms(tcx, *inner),
        gossamer_types::TyKind::Adt { def, substs }
            if def.local == u32::MAX || def.local == u32::MAX - 1 =>
        {
            let is_blob = |arm: usize| {
                substs
                    .types()
                    .get(arm)
                    .is_none_or(|payload| has_counted_blob_meta(tcx, *payload))
            };
            Some((is_blob(0), def.local == u32::MAX - 1 || is_blob(1)))
        }
        _ => None,
    }
}

/// The slot helpers, as `(retain, release)`, for a holder of type `ty`: the
/// pair of one arm for a `Result` whose other payload is not a copy blob, so
/// that payload - a number, or a value its own kind gives back - is never read
/// by them.
pub fn option_slot_helpers(tcx: &TyCtxt, ty: Ty) -> (&'static str, &'static str) {
    match blob_arms(tcx, ty) {
        Some((true, false)) => (
            "gos_rt_option_slot_retain_ok",
            "gos_rt_option_slot_release_ok",
        ),
        Some((false, true)) => (
            "gos_rt_option_slot_retain_err",
            "gos_rt_option_slot_release_err",
        ),
        _ => ("gos_rt_option_slot_retain", "gos_rt_option_slot_release"),
    }
}

/// Whether the `Some` / `Ok` payload of the carrier `ty` is never a copy blob,
/// so a share of one is never taken on it.
pub(crate) fn ok_arm_is_no_blob(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(blob_arms(tcx, ty), Some((false, _)))
}

/// The `gos_rt_result_payload_release` kind of a carrier arm holding `t`: `1`
/// a `String`, `2` a `Vec` / slice, `4` a counted node (an `errors::Error`
/// cell, a payload-enum node, or a callable's environment), `8` a `Weak`, or
/// `None` for a payload that is not counted heap storage. The one answer every
/// carrier ownership table starts from.
pub(crate) fn counted_payload_kind(tcx: &TyCtxt, t: Ty) -> Option<u8> {
    use gossamer_types::TyKind;
    if tcx.is_weak_ty(t) {
        return Some(8);
    }
    if tcx.is_counted_node(t) {
        return Some(4);
    }
    match tcx.kind_of(t) {
        TyKind::String => Some(1),
        TyKind::Vec(_) | TyKind::Slice(_) => Some(2),
        TyKind::DynError => Some(4),
        _ => None,
    }
}

/// [`counted_payload_kind`], or the kind of a table (see
/// [`table_payload_kind`]).
pub(crate) fn held_payload_kind(tcx: &TyCtxt, t: Ty) -> Option<u8> {
    counted_payload_kind(tcx, t)
        .or_else(|| table_payload_kind(tcx, t).and_then(|kind| u8::try_from(kind).ok()))
}

/// The child kind of the payload word of an `Option` / `Result` of type `ty`,
/// when that word holds a heap value on every arm that has one: an `Option`'s
/// `None` payload word is zero, which the child walk skips, and a `Result`
/// qualifies only when both arms carry the same heap kind.
pub(crate) fn carrier_payload_child_kind(tcx: &TyCtxt, ty: Ty) -> Option<i64> {
    let (ok, err) = carrier_arm_child_kinds(tcx, ty)?;
    match (ok, err) {
        (Some(ok), None) if is_option_ty(tcx, ty) => Some(ok),
        (Some(ok), Some(err)) if ok == err => Some(ok),
        _ => None,
    }
}

/// The heap child kind (`RC_CHILD_RC`, `RC_CHILD_VEC`, a table, ...) the
/// `Ok` / `Some` and `Err` arms of carrier `ty` hold, `None` for an arm that
/// holds no heap value, or `None` overall when `ty` is no carrier.
pub(crate) fn carrier_arm_child_kinds(tcx: &TyCtxt, ty: Ty) -> Option<(Option<i64>, Option<i64>)> {
    use gossamer_types::TyKind;
    let TyKind::Adt { def, substs } = tcx.kind_of(ty) else {
        return None;
    };
    if def.local != u32::MAX && def.local != u32::MAX - 1 {
        return None;
    }
    let child_kind = |t: Ty| match tcx.kind_of(t) {
        _ if tcx.is_weak_ty(t) => Some(gossamer_abi::rc::RC_CHILD_WEAK),
        _ if tcx.is_counted_node(t) => Some(gossamer_abi::rc::RC_CHILD_RC),
        TyKind::String => Some(gossamer_abi::rc::RC_CHILD_RC),
        TyKind::Vec(_) | TyKind::Slice(_) => Some(gossamer_abi::rc::RC_CHILD_VEC),
        TyKind::HashMap { .. } => Some(gossamer_abi::rc::RC_CHILD_MAP),
        TyKind::JsonValue => Some(gossamer_abi::rc::RC_CHILD_JSON),
        _ => slots::handle_container(tcx, t).map(|container| match container {
            HandleContainer::Set => gossamer_abi::rc::RC_CHILD_SET,
            HandleContainer::Deque => gossamer_abi::rc::RC_CHILD_DEQUE,
            HandleContainer::Heap => gossamer_abi::rc::RC_CHILD_HEAP,
        }),
    };
    let tys = substs.types();
    Some((
        tys.first().and_then(|t| child_kind(*t)),
        tys.get(1).and_then(|t| child_kind(*t)),
    ))
}

/// Whether `ty` is an `Option`.
fn is_option_ty(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(tcx.kind_of(ty), gossamer_types::TyKind::Adt { def, .. } if def.local == u32::MAX - 1)
}

/// The child entries that name the heap payload of a carrier of type `ty`
/// whose discriminant is at `word`: one entry for a payload of one kind on
/// every arm that has one, otherwise one gated entry per arm holding a heap
/// value. Copy-blob arms are named by the caller's gated blob entry.
pub(crate) fn carrier_heap_child_entries(tcx: &TyCtxt, ty: Ty, word: i64) -> Vec<i64> {
    use gossamer_abi::rc::{RC_CHILD_KIND_SHIFT, rc_child_gated_heap_kind};
    if let Some(kind) = carrier_payload_child_kind(tcx, ty) {
        return vec![(kind << RC_CHILD_KIND_SHIFT) | (word + 1)];
    }
    let Some((ok, err)) = carrier_arm_child_kinds(tcx, ty) else {
        return Vec::new();
    };
    [(0, ok), (1, err)]
        .into_iter()
        .filter_map(|(gate, kind)| rc_child_gated_heap_kind(gate, kind?))
        .map(|kind| (kind << RC_CHILD_KIND_SHIFT) | (word + 1))
        .collect()
}

/// The `gos_rt_result_payload_release` kind of a `json::Value` payload. A
/// carrier in a field or an element holds a counted share of the handle; one in
/// a variable is the only owner of its handle (`insert_json_frees`), so
/// [`held_payload_kind`] leaves it out.
pub(crate) const JSON_PAYLOAD_KIND: u8 = 3;

/// The field kind of an `Option` / `Result` whose `Some` / `Ok` payload is a
/// heap value the carrier owns, or `None` for any other type.
pub(crate) fn carrier_field_kind(tcx: &TyCtxt, ty: Ty) -> Option<FieldRcKind> {
    use gossamer_types::TyKind;
    let TyKind::Adt { def, substs } = tcx.kind_of(ty) else {
        return None;
    };
    if def.local != u32::MAX && def.local != u32::MAX - 1 {
        return None;
    }
    let arm = |payload: Option<&Ty>| {
        payload
            .and_then(|t| match tcx.kind_of(*t) {
                TyKind::JsonValue => Some(JSON_PAYLOAD_KIND),
                _ => held_payload_kind(tcx, *t),
            })
            .unwrap_or(0)
    };
    let types = substs.types();
    let (ok, err) = (arm(types.first()), arm(types.get(1)));
    (ok != 0 || err != 0).then_some(FieldRcKind::Carrier { ok, err })
}

/// Runtime ownership operations for one field of inline aggregate storage.
pub struct AggregateOwnershipField {
    /// Field indices from the aggregate root to the owned value.
    pub path: Vec<u32>,
    /// Runtime helper that gives a copied field its own share.
    pub retain: &'static str,
    /// Runtime helper that relinquishes a field's share.
    pub release: &'static str,
    /// Whether the helpers receive the slot address instead of its value.
    pub by_address: bool,
    /// Payload ownership kinds for the two arms of a carrier field.
    pub carrier: Option<(u8, u8)>,
}

/// Ownership operations shared by frame and persistent aggregate storage.
pub fn aggregate_ownership_fields(tcx: &TyCtxt, ty: Ty) -> Vec<AggregateOwnershipField> {
    ownership_fields(tcx, ty, aggregate_rc_field_paths(tcx, ty))
}

/// Ownership operations for a whole persistent value, including a scalar handle.
pub fn value_ownership_fields(tcx: &TyCtxt, ty: Ty) -> Vec<AggregateOwnershipField> {
    let paths = value_field_kind(tcx, ty).map_or_else(
        || aggregate_rc_field_paths(tcx, ty),
        |kind| vec![(Vec::new(), kind)],
    );
    ownership_fields(tcx, ty, paths)
}

fn ownership_fields(tcx: &TyCtxt, ty: Ty, paths: AggFieldPaths) -> Vec<AggregateOwnershipField> {
    paths
        .into_iter()
        .map(|(path, kind)| {
            let (retain, release) = match kind {
                FieldRcKind::Rc
                    if holder_copies::field_ty_at(tcx, ty, &path).is_some_and(|t| {
                        matches!(tcx.kind_of(t), gossamer_types::TyKind::String)
                    }) =>
                {
                    ("gos_rt_str_retain_typed", "gos_rt_str_free_typed")
                }
                FieldRcKind::Carrier { .. } => (
                    "gos_rt_result_payload_retain",
                    "gos_rt_result_payload_release",
                ),
                _ => kind.helpers(),
            };
            AggregateOwnershipField {
                path,
                retain,
                release,
                by_address: kind.is_value_container(),
                carrier: match kind {
                    FieldRcKind::Carrier { ok, err } => Some((ok, err)),
                    _ => None,
                },
            }
        })
        .collect()
}

/// The helper family for a field type, or `None` when the field owns no
/// heap child this walk should free.
pub(crate) fn value_field_kind(tcx: &TyCtxt, t: Ty) -> Option<FieldRcKind> {
    use gossamer_types::TyKind;
    // A `Vec`/`[T]` field frees through the vec allocator's own
    // count at its owner's death; a projected reassignment
    // (`c.field = [...]`) releases the old buffer before the store
    // and retains the new one after it (the projected-store arm in
    // the field-gap pass), so the RHS temp's own cleanup and the
    // death free each hold their own share.
    // The container families a struct field can hold whose storage is
    // reached through a handle that carries no reference count. A copy of
    // the field would otherwise name one store under two owners, so the
    // copy takes a store of its own and the field's death frees it.
    const HASH_SET_DEF_LOCAL: u32 = u32::MAX - 7;
    const BTREE_SET_DEF_LOCAL: u32 = u32::MAX - 18;
    const VEC_DEQUE_DEF_LOCAL: u32 = u32::MAX - 19;
    const BINARY_HEAP_DEF_LOCAL: u32 = u32::MAX - 28;
    const MIN_HEAP_DEF_LOCAL: u32 = u32::MAX - 30;
    const VEC_QUEUE_DEF_LOCAL: u32 = u32::MAX - 31;
    const VEC_STACK_DEF_LOCAL: u32 = u32::MAX - 32;
    if matches!(tcx.kind_of(t), TyKind::Vec(_) | TyKind::Slice(_)) {
        Some(FieldRcKind::Vec)
    } else if matches!(tcx.kind_of(t), TyKind::HashMap { .. }) {
        Some(FieldRcKind::Map)
    } else if matches!(tcx.kind_of(t), TyKind::JsonValue) {
        Some(FieldRcKind::Json)
    } else if let TyKind::Adt { def, .. } = tcx.kind_of(t)
        && let Some(kind) = match def.local {
            HASH_SET_DEF_LOCAL | BTREE_SET_DEF_LOCAL => Some(FieldRcKind::Set),
            VEC_DEQUE_DEF_LOCAL | VEC_QUEUE_DEF_LOCAL | VEC_STACK_DEF_LOCAL => {
                Some(FieldRcKind::Deque)
            }
            BINARY_HEAP_DEF_LOCAL | MIN_HEAP_DEF_LOCAL => Some(FieldRcKind::Heap),
            _ => None,
        }
    {
        Some(kind)
    } else if let TyKind::Iterator(item) = tcx.kind_of(t) {
        Some(if lazy_iter_is_pair_state(tcx, *item) {
            FieldRcKind::IterPair
        } else {
            FieldRcKind::Iter
        })
    } else if let Some(kind) = carrier_field_kind(tcx, t) {
        Some(kind)
    } else if tcx.is_rc_managed(t) {
        Some(if tcx.is_weak_ty(t) {
            FieldRcKind::Weak
        } else {
            FieldRcKind::Rc
        })
    } else {
        None
    }
}

pub(crate) fn aggregate_rc_field_paths(tcx: &TyCtxt, ty: Ty) -> AggFieldPaths {
    fn recursable(tcx: &TyCtxt, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        match tcx.kind_of(ty) {
            TyKind::Adt { def, .. } => def.local < u32::MAX - 16 && !tcx.is_inline_enum_ty(ty),
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            _ => false,
        }
    }
    fn walk(tcx: &TyCtxt, ty: Ty, prefix: &mut Vec<u32>, out: &mut AggFieldPaths) {
        use gossamer_types::TyKind;
        // By-value aggregates cannot contain themselves because that would
        // have infinite size, so the structural walk terminates without an
        // arbitrary nesting limit.
        let field_tys: Vec<Ty> = match tcx.kind_of(ty) {
            TyKind::Adt { def, substs }
                if def.local < u32::MAX - 16 && !tcx.is_inline_enum_ty(ty) =>
            {
                match tcx.adt_field_tys(*def, substs) {
                    Some(fields) => fields.to_vec(),
                    None => return,
                }
            }
            TyKind::Tuple(elems) => elems.clone(),
            TyKind::Array { elem, len } => vec![*elem; len.to_usize()],
            _ => return,
        };
        for (i, t) in field_tys.iter().enumerate() {
            let idx = u32::try_from(i).unwrap_or(0);
            if let Some(kind) = value_field_kind(tcx, *t) {
                prefix.push(idx);
                out.push((prefix.clone(), kind));
                prefix.pop();
            } else if recursable(tcx, *t) {
                prefix.push(idx);
                walk(tcx, *t, prefix, out);
                prefix.pop();
            }
        }
    }
    let mut out = Vec::new();
    let mut prefix = Vec::new();
    walk(tcx, ty, &mut prefix, &mut out);
    out
}

/// Forward-propagates a concrete local type through `B = Copy(A)` chains: when
/// `A` has a resolved type but `B` was left an inference variable, `B` takes
/// `A`'s type. A fixpoint, so chains (`A -> B -> C`) settle fully. Run before
/// the RC passes so a `?` / `unwrap` extraction (typed from the scrutinee's
/// substs) copied into an otherwise-`Var` binding is recognised as RC-managed
/// and released - without it the extracted `String` leaks.
pub(crate) fn propagate_copy_types(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    use gossamer_types::TyKind;
    let n = body.locals.len();
    let unresolved = |ty| matches!(tcx.kind_of(ty), TyKind::Var(_) | TyKind::Error);
    // Type of `base.Field(idx)`, seeing through one `&`. Used to flow a
    // resolved aggregate's field type onto an otherwise-`Var` destination -
    // e.g. `inner = Copy(a.Field(0))` once `a` is known to be a struct.
    let field_ty = |base_ty: gossamer_types::Ty, idx: u32| -> Option<gossamer_types::Ty> {
        let mut t = base_ty;
        if let TyKind::Ref { inner, .. } = tcx.kind_of(t) {
            t = *inner;
        }
        match tcx.kind_of(t) {
            TyKind::Adt { def, substs } => tcx
                .adt_field_tys(*def, substs)
                .and_then(|tys| tys.get(idx as usize).copied()),
            TyKind::Tuple(elems) => elems.get(idx as usize).copied(),
            TyKind::Array { elem, len } if (idx as usize) < len.to_usize() => Some(*elem),
            _ => None,
        }
    };
    let mut changed = true;
    while changed {
        changed = false;
        let updates: Vec<(usize, gossamer_types::Ty)> = body
            .blocks
            .iter()
            .flat_map(|b| &b.stmts)
            .filter_map(|stmt| {
                let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(p)),
                } = &stmt.kind
                else {
                    return None;
                };
                if !place.projection.is_empty()
                    || (place.local.0 as usize) >= n
                    || (p.local.0 as usize) >= n
                    || !unresolved(body.locals[place.local.0 as usize].ty)
                {
                    return None;
                }
                let src_ty = body.locals[p.local.0 as usize].ty;
                if unresolved(src_ty) {
                    return None;
                }
                // Bare copy: destination inherits the source type directly.
                if p.projection.is_empty() {
                    return Some((place.local.0 as usize, src_ty));
                }
                // Single field projection: destination inherits the field type,
                // so a chain `a.inner.tag` resolves one level per fixpoint pass.
                if let [crate::ir::Projection::Field(idx)] = p.projection.as_slice() {
                    if let Some(ft) = field_ty(src_ty, *idx) {
                        if !unresolved(ft) {
                            return Some((place.local.0 as usize, ft));
                        }
                    }
                }
                None
            })
            .collect();
        for (d, ty) in updates {
            if unresolved(body.locals[d].ty) {
                body.locals[d].ty = ty;
                changed = true;
            }
        }
    }
}

/// Whether the call `name` answering into `dest` hands the frame a counted
/// aggregate blob: a runtime call that always does, or a container read whose
/// element is an addressed aggregate, which answers a blob of its words.
fn answers_counted_blob(
    name: &str,
    dest: Local,
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
) -> bool {
    use gossamer_types::TyKind;
    if gossamer_abi::answers_counted_payload(name) {
        return true;
    }
    if !gossamer_abi::answers_counted_element(name) {
        return false;
    }
    let Some(local) = body.locals.get(dest.0 as usize) else {
        return false;
    };
    match tcx.kind_of(local.ty) {
        TyKind::Adt { def, substs } if def.local == u32::MAX || def.local == u32::MAX - 1 => substs
            .types()
            .first()
            .is_some_and(|elem| tcx.elem_is_addressed_aggregate(*elem)),
        _ => false,
    }
}

/// Runtime calls that answer one of the sequence's OWN elements, wrapped in a
/// carrier: the payload is the container's value, not a fresh one.
///
/// The combinator each shim implements is what the ABI registry declares, so
/// the set is derived rather than spelled: `max`, `min`, their `_by` and
/// `_by_key` forms, `find`, and `reduce` each hand back an element the
/// sequence still holds, exactly as `first` / `last` / an index read do.
fn answers_borrowed_element(name: &str) -> bool {
    if matches!(
        name,
        "gos_rt_vec_get_i128"
            | "gos_rt_vec_get_opt"
            | "gos_rt_vec_first"
            | "gos_rt_vec_last"
            | "gos_rt_bheap_peek_elem"
            | "gos_rt_deque_peek_front"
            | "gos_rt_deque_peek_back"
            // The upgrade's fresh strong reference is pinned by the shadow
            // local `gos_rt_weak_opt_payload` answers, so the carrier's
            // payload is a view of what that handle already owns.
            | "gos_rt_rc_weak_upgrade_opt"
    ) {
        return true;
    }
    gossamer_abi::combinator_abi_of(name).is_some_and(|abi| {
        matches!(
            abi.combinator,
            "max" | "min" | "max_by" | "min_by" | "max_by_key" | "min_by_key" | "find" | "reduce"
        )
    })
}

/// The call that takes a share of the table an `Option` of type `ty` holds, or
/// `None` when it holds none.
fn option_table_share(tcx: &TyCtxt, ty: Ty) -> Option<&'static str> {
    let gossamer_types::TyKind::Adt { substs, .. } = tcx.kind_of(ty) else {
        return None;
    };
    if !is_option_ty(tcx, ty) {
        return None;
    }
    tables::table_share_helpers(tcx, *substs.types().first()?).map(|(share, _)| share)
}

/// Whether a call answered `local` as an element its container keeps.
fn answered_by_lending_call(body: &Body, local: Local) -> bool {
    body.blocks.iter().any(|block| {
        matches!(&block.terminator, Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } if destination.local == local
            && destination.projection.is_empty()
            && (answers_borrowed_element(name) || returns_borrowed_pointer(name)))
    })
}

/// Whether `local = Copy(src)` gives `local` a share of its own: `src` is a
/// field (`p.f`, `o.p.f`) of an aggregate, reached by value or through a
/// reference, that holds a counted value. The extract is retained where it
/// happens, and `local` gives that share back as an owner
/// (`insert_rc_releases`).
pub(crate) fn field_extract_mints_share(tcx: &TyCtxt, body: &Body, src: &Place) -> bool {
    extracted_field_kind(tcx, body, src).is_some_and(|kind| !kind.is_value_container())
}

/// How the counted field that `src` reads out of an aggregate is held, or
/// `None` when `src` is not a counted field reached through fields alone.
fn extracted_field_kind(tcx: &TyCtxt, body: &Body, src: &Place) -> Option<FieldRcKind> {
    let path: Vec<u32> = src
        .projection
        .iter()
        .map(|step| match step {
            crate::ir::Projection::Field(index) => Some(*index),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let decl = body.locals.get(src.local.0 as usize)?;
    if path.is_empty() {
        return None;
    }
    aggregate_rc_field_paths(tcx, pointee_of(tcx, decl.ty))
        .into_iter()
        .find_map(|(field, kind)| (field == path).then_some(kind))
}

/// Carrier locals that view a slot a container still owns: the answer of a
/// call that hands back one of the sequence's own elements (`xs.first()`,
/// `xs.max_by_key(f)`), a carrier read in place out of a fixed array or an
/// aggregate field, and every plain copy of one. Their payload is the
/// container's, not a share the frame holds.
fn borrowed_carriers(body: &Body) -> Vec<bool> {
    let n_locals = body.locals.len();
    let mut borrowed_enum_src = vec![false; n_locals];
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
            // `gos_load` reads a field of the element a loop stands on.
            && (answers_borrowed_element(name.as_str()) || name == "gos_load")
        {
            borrowed_enum_src[destination.local.0 as usize] = true;
        }
    }
    // A carrier read straight out of a container or aggregate slot - the
    // `defs[i]` of a by-value `[Option<Vec<i64>>; N]`, a struct's carrier
    // field - is the same borrow those helpers answer, but a fixed array and
    // a by-value aggregate are indexed IN PLACE, so the read is a projected
    // copy rather than a call and nothing above sees it. The payload
    // extracted from such a carrier belongs to the container, whose own
    // per-element release gives it back; classifying it as owned frees it
    // under every other holder.
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && !src.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && src.projection.iter().all(|p| {
                    matches!(
                        p,
                        crate::ir::Projection::Field(_) | crate::ir::Projection::Index(_)
                    )
                })
            {
                borrowed_enum_src[place.local.0 as usize] = true;
            }
        }
    }
    // Propagate forward through plain copies (`let opt = row[0]` then
    // matching on a scrutinee temp copied from `opt`).
    {
        let copy_edges: Vec<(usize, usize)> = body
            .blocks
            .iter()
            .flat_map(|b| &b.stmts)
            .filter_map(|stmt| {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(p)),
                } = &stmt.kind
                    && place.projection.is_empty()
                    && p.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                    && (p.local.0 as usize) < n_locals
                {
                    Some((place.local.0 as usize, p.local.0 as usize))
                } else {
                    None
                }
            })
            .collect();
        let mut changed = true;
        while changed {
            changed = false;
            for &(dest, src) in &copy_edges {
                // A `mut` binding is a value of its own, never a view.
                if borrowed_enum_src[src] && !borrowed_enum_src[dest] && !body.locals[dest].mutable
                {
                    borrowed_enum_src[dest] = true;
                    changed = true;
                }
            }
        }
    }
    // An `unwrap` that empties its carrier right after hands over the share
    // the carrier took (`own_carrier_payloads`), so nothing is borrowed.
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            target: Some(target),
            ..
        } = &block.terminator
            && matches!(
                name.as_str(),
                "gos_rt_option_unwrap" | "gos_rt_result_unwrap"
            )
            && let Some(Operand::Copy(carrier)) = args.first()
            && carrier.projection.is_empty()
            && (carrier.local.0 as usize) < n_locals
            && let Some(next) = body.blocks.get(target.0 as usize)
            && empties_carrier(next.stmts.first(), carrier.local)
        {
            borrowed_enum_src[carrier.local.0 as usize] = false;
        }
    }
    borrowed_enum_src
}

/// Takes the frame's share of the payload a fallback accessor answers from a
/// carrier that views a container's element.
///
/// `unwrap_or` on a carrier answers the `Some` payload or a retained fallback,
/// and the binding that takes the answer releases it. A carrier the frame
/// owns hands its payload's share over with it; a carrier that views an
/// element does not, so its payload takes a share before the call and both
/// arms answer one owned share.
pub(crate) fn retain_borrowed_fallback_payloads(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let mut borrowed = borrowed_carriers(body);
    // A carrier copied out of a slot that took a share of its own payload
    // when it was copied owns that share, which the fallback accessor takes
    // over; it views nothing. So does a carrier every write of which copies
    // such a carrier.
    let n_locals = body.locals.len();
    let mut owned = vec![false; n_locals];
    let mut whole_writes: Vec<Vec<Option<Local>>> = vec![Vec::new(); n_locals];
    for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
        let StatementKind::Assign { place, rvalue } = &stmt.kind else {
            continue;
        };
        match rvalue {
            Rvalue::CallIntrinsic { name, args } if *name == "gos_rt_result_payload_retain" => {
                if let Some(Operand::Copy(carrier)) = args.first()
                    && carrier.projection.is_empty()
                    && let Some(slot) = owned.get_mut(carrier.local.0 as usize)
                {
                    *slot = true;
                }
            }
            _ => {}
        }
        if place.projection.is_empty() && (place.local.0 as usize) < n_locals {
            let empty = matches!(rvalue, Rvalue::CallIntrinsic { name: "gos_rt_result_new", args }
                if matches!(args.as_slice(), [_, Operand::Const(ConstValue::Int(0))]));
            // An empty carrier holds no payload to own or to view.
            if empty {
                continue;
            }
            let source = match rvalue {
                Rvalue::Use(Operand::Copy(src)) if src.projection.is_empty() => Some(src.local),
                _ => None,
            };
            whole_writes[place.local.0 as usize].push(source);
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for local in 0..n_locals {
            if owned[local] || whole_writes[local].is_empty() {
                continue;
            }
            let all_owned_copies = whole_writes[local].iter().all(|source| {
                source.is_some_and(|src| owned.get(src.0 as usize).copied().unwrap_or(false))
            });
            if all_owned_copies {
                owned[local] = true;
                changed = true;
            }
        }
    }
    for (slot, owned) in borrowed.iter_mut().zip(&owned) {
        if *owned {
            *slot = false;
        }
    }
    let sites: Vec<(usize, Local, i64)> = body
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(block_index, block)| {
            let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } = &block.terminator
            else {
                return None;
            };
            let kind = match name.as_str() {
                "gos_rt_result_unwrap_or_str" => 1,
                "gos_rt_result_unwrap_or_vec" => 2,
                "gos_rt_result_unwrap_or_node" => 4,
                _ => return None,
            };
            match args.first() {
                Some(Operand::Copy(carrier))
                    if carrier.projection.is_empty()
                        && borrowed
                            .get(carrier.local.0 as usize)
                            .copied()
                            .unwrap_or(false) =>
                {
                    Some((block_index, carrier.local, kind))
                }
                _ => None,
            }
        })
        .collect();
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for (block_index, carrier, kind) in sites {
        let sink = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(crate::ir::LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let block = &mut body.blocks[block_index];
        let span = block.span;
        block.stmts.push(Statement {
            kind: StatementKind::Assign {
                place: Place::local(sink),
                rvalue: Rvalue::CallIntrinsic {
                    name: "gos_rt_result_payload_retain",
                    args: vec![
                        Operand::Copy(Place::local(carrier)),
                        Operand::Const(ConstValue::Int(i128::from(kind))),
                        Operand::Const(ConstValue::Int(0)),
                    ],
                },
            },
            span,
            inlined: None,
        });
    }
}

/// `Vec` locals that hold a counted share of every value they are given.
///
/// A local built by a call (`let mut v = #[]`) and later rebound by a bare copy
/// (`v = f()?`, where the extraction lands in a temporary first) holds values
/// with two kinds of owner: the call's result is the local's own, and a copied
/// value is its source's. Which one it holds at a later rebinding depends on
/// the path taken, so no single owner can give the replaced value back. Such a
/// local takes a share of each value copied into it instead, and releases
/// whatever it holds before every rebinding and at every return, the way a
/// `String` binding does; the source keeps its own share.
///
/// So does a local that starts as a copy of a parameter, which is the caller's
/// value, and is rebound later.
///
/// Only a local whose value is never copied on into another local qualifies:
/// that copy would take no share, and would dangle once the local rebinds.
pub(crate) fn rebound_vec_owners(body: &Body, tcx: &gossamer_types::TyCtxt) -> Vec<bool> {
    use gossamer_types::TyKind;
    let n = body.locals.len();
    let arity = body.arity as usize;
    let is_vec = |i: usize| {
        i < n
            && matches!(
                tcx.kind_of(body.locals[i].ty),
                TyKind::Vec(_) | TyKind::Slice(_)
            )
    };
    let mut call_defs = vec![0u32; n];
    let mut copy_defs = vec![0u32; n];
    let mut from_parameter = vec![false; n];
    let mut disqualified = vec![false; n];
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if place.projection.is_empty() && (place.local.0 as usize) < n {
                let d = place.local.0 as usize;
                match rvalue {
                    Rvalue::Use(Operand::Const(ConstValue::Int(0))) => {}
                    Rvalue::Use(Operand::Copy(src))
                        if src.projection.is_empty() && src.local != place.local =>
                    {
                        if is_vec(src.local.0 as usize) {
                            copy_defs[d] += 1;
                            from_parameter[d] |= (1..=arity).contains(&(src.local.0 as usize));
                        } else {
                            disqualified[d] = true;
                        }
                    }
                    _ => disqualified[d] = true,
                }
            }
            // A bare copy of the local into another local names its value
            // without a share of its own.
            if let Rvalue::Use(Operand::Copy(src)) = rvalue
                && src.projection.is_empty()
                && (src.local.0 as usize) < n
                && place.local != Local::RETURN
            {
                disqualified[src.local.0 as usize] = true;
            }
        }
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
            && (destination.local.0 as usize) < n
        {
            let d = destination.local.0 as usize;
            let borrowed = matches!(
                callee,
                Operand::Const(ConstValue::Str(name))
                    if returns_borrowed_pointer(name.as_str())
            );
            if !destination.projection.is_empty() || borrowed {
                disqualified[d] = true;
            } else {
                call_defs[d] += 1;
            }
        }
    }
    (0..n)
        .map(|i| {
            i > arity
                && is_vec(i)
                && !body.locals[i].region
                && !disqualified[i]
                && copy_defs[i] > 0
                && (call_defs[i] > 0 || (from_parameter[i] && copy_defs[i] > 1))
        })
        .collect()
}

/// The local each local is a bare copy of, when its one definition beside
/// the entry zero-init is `Use(Copy(source))`.
fn sole_copy_sources(body: &Body) -> Vec<Option<Local>> {
    let n = body.locals.len();
    let mut defs = vec![0u32; n];
    let mut source: Vec<Option<Local>> = vec![None; n];
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            let d = place.local.0 as usize;
            if !place.projection.is_empty() || d >= n {
                continue;
            }
            match rvalue {
                Rvalue::Use(Operand::Const(ConstValue::Int(0))) => {}
                Rvalue::Use(Operand::Copy(src))
                    if src.projection.is_empty() && src.local != place.local =>
                {
                    defs[d] += 1;
                    source[d] = Some(src.local);
                }
                _ => defs[d] += 1,
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && (destination.local.0 as usize) < n
        {
            defs[destination.local.0 as usize] += 1;
        }
    }
    (0..n)
        .map(|i| if defs[i] == 1 { source[i] } else { None })
        .collect()
}

/// `local` and each local it is, through `sources`, a bare copy of in turn.
fn copy_chain(sources: &[Option<Local>], local: Local) -> impl Iterator<Item = Local> + '_ {
    let mut next = Some(local);
    let mut steps = 0usize;
    std::iter::from_fn(move || {
        let current = next?;
        steps += 1;
        // Each step follows one definition, so a chain longer than the
        // locals there are has gone round a cycle.
        next = if steps > sources.len() {
            None
        } else {
            sources.get(current.0 as usize).copied().flatten()
        };
        Some(current)
    })
}

/// Turns into a no-op each release in `body`'s landing-pad code of a local
/// that some path through the pad already gave back, with no assignment
/// between: the passes that give back a pad's values place their releases
/// separately, and a value is given back once.
pub(crate) fn drop_repeated_pad_releases(body: &mut Body) {
    use std::collections::HashSet;
    let Some(pads) = crate::lower::builder::unwind::UnwindPads::of(body) else {
        return;
    };
    let n = body.blocks.len();
    let in_pad: Vec<bool> = body
        .blocks
        .iter()
        .map(|b| pads.pad_code.contains(&b.id))
        .collect();
    let released_by = |stmt: &Statement| -> Option<Local> {
        match &stmt.kind {
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } if crate::uniqueness::is_release_intrinsic(name) => match args.first() {
                Some(Operand::Copy(place)) if place.projection.is_empty() => Some(place.local),
                _ => None,
            },
            _ => None,
        }
    };
    let assigned_by = |stmt: &Statement| -> Option<Local> {
        match &stmt.kind {
            StatementKind::Assign { place, rvalue }
                if place.projection.is_empty()
                    && !matches!(rvalue, Rvalue::Use(Operand::Const(_))) =>
            {
                Some(place.local)
            }
            _ => None,
        }
    };
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for bi in (0..n).filter(|&bi| in_pad[bi]) {
        for succ in terminator_successors(&body.blocks[bi].terminator) {
            let si = succ.0 as usize;
            if si < n && in_pad[si] {
                preds[si].push(bi);
            }
        }
    }
    // Locals some path has given back since it last assigned them.
    let mut out: Vec<HashSet<Local>> = vec![HashSet::new(); n];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..n).filter(|&bi| in_pad[bi]) {
            let mut given: HashSet<Local> = preds[bi]
                .iter()
                .flat_map(|&p| out[p].iter().copied())
                .collect();
            for stmt in &body.blocks[bi].stmts {
                if let Some(local) = released_by(stmt) {
                    given.insert(local);
                } else if let Some(local) = assigned_by(stmt) {
                    given.remove(&local);
                }
            }
            if let Terminator::Call { destination, .. } = &body.blocks[bi].terminator
                && destination.projection.is_empty()
            {
                given.remove(&destination.local);
            }
            if out[bi] != given {
                out[bi] = given;
                changed = true;
            }
        }
    }
    for bi in (0..n).filter(|&bi| in_pad[bi]) {
        let mut given: HashSet<Local> = preds[bi]
            .iter()
            .flat_map(|&p| out[p].iter().copied())
            .collect();
        for stmt in &mut body.blocks[bi].stmts {
            if let Some(local) = released_by(stmt) {
                if !given.insert(local) {
                    stmt.kind = StatementKind::Nop;
                }
            } else if let Some(local) = assigned_by(stmt) {
                given.remove(&local);
            }
        }
    }
}

/// The landing-pad temporaries each `Resume` block of `body` holds, by block:
/// those some path through the pad's code assigns and none gives back since,
/// by a release already made (a statement) or placed (`gaps`, `field_gaps`).
/// A path that never assigns one leaves it null, which a release ignores; a
/// path that gave one back already rules out a second release.
fn pad_owned_at_resume(
    body: &Body,
    pad_code: &std::collections::HashSet<crate::ir::BlockId>,
    pad_only: &std::collections::HashSet<Local>,
    gaps: &[Vec<Vec<(bool, Local)>>],
    field_gaps: &[Vec<Vec<FieldGap>>],
) -> Vec<(usize, std::collections::HashSet<Local>)> {
    use std::collections::HashSet;
    /// Held and given-back temporaries on some path to a point.
    #[derive(Clone, Default, PartialEq)]
    struct State {
        held: HashSet<Local>,
        given_back: HashSet<Local>,
    }
    let n = body.blocks.len();
    let in_pad = |bi: usize| pad_code.contains(&body.blocks[bi].id);
    let released_at = |bi: usize, at: usize| -> Vec<Local> {
        let mut out: Vec<Local> = gaps[bi][at]
            .iter()
            .filter(|(is_retain, _)| !is_retain)
            .map(|(_, local)| *local)
            .collect();
        out.extend(
            field_gaps[bi][at]
                .iter()
                .filter(|(is_retain, ..)| !is_retain)
                .map(|(_, local, ..)| *local),
        );
        out
    };
    let give_back = |state: &mut State, local: Local| {
        if state.held.remove(&local) {
            state.given_back.insert(local);
        }
    };
    let transfer = |bi: usize, mut state: State| -> State {
        let block = &body.blocks[bi];
        for (si, stmt) in block.stmts.iter().enumerate() {
            for local in released_at(bi, si) {
                give_back(&mut state, local);
            }
            if let StatementKind::Assign { place, rvalue } = &stmt.kind {
                if let Rvalue::CallIntrinsic { name, args } = rvalue
                    && crate::uniqueness::is_release_intrinsic(name)
                    && let Some(Operand::Copy(released)) = args.first()
                {
                    give_back(&mut state, released.local);
                } else if place.projection.is_empty() && pad_only.contains(&place.local) {
                    // A constant (the null a release leaves) holds nothing.
                    if matches!(rvalue, Rvalue::Use(Operand::Const(_))) {
                        state.held.remove(&place.local);
                    } else {
                        state.held.insert(place.local);
                    }
                }
            }
        }
        for local in released_at(bi, block.stmts.len()) {
            give_back(&mut state, local);
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
            && pad_only.contains(&destination.local)
        {
            state.held.insert(destination.local);
        }
        state
    };
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (bi, block) in body.blocks.iter().enumerate() {
        if !in_pad(bi) {
            continue;
        }
        for succ in terminator_successors(&block.terminator) {
            let si = succ.0 as usize;
            if si < n && in_pad(si) {
                preds[si].push(bi);
            }
        }
    }
    let mut out: Vec<State> = vec![State::default(); n];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..n).filter(|&bi| in_pad(bi)) {
            let mut start = State::default();
            for &p in &preds[bi] {
                start.held.extend(out[p].held.iter().copied());
                start.given_back.extend(out[p].given_back.iter().copied());
            }
            let end = transfer(bi, start);
            if out[bi] != end {
                out[bi] = end;
                changed = true;
            }
        }
    }
    (0..n)
        .filter(|&bi| in_pad(bi) && matches!(body.blocks[bi].terminator, Terminator::Resume))
        .map(|bi| {
            let state = &out[bi];
            let held: HashSet<Local> = state.held.difference(&state.given_back).copied().collect();
            (bi, held)
        })
        .filter(|(_, held)| !held.is_empty())
        .collect()
}

/// The blocks a terminator continues in.
fn terminator_successors(terminator: &Terminator) -> Vec<crate::ir::BlockId> {
    match terminator {
        Terminator::Goto { target } | Terminator::Drop { target, .. } => vec![*target],
        Terminator::SwitchInt { arms, default, .. } => arms
            .iter()
            .map(|(_, block)| *block)
            .chain(std::iter::once(*default))
            .collect(),
        Terminator::Call { target, .. } => target.iter().copied().collect(),
        Terminator::Assert { target, .. } => vec![*target],
        Terminator::Return
        | Terminator::Resume
        | Terminator::Unreachable
        | Terminator::Panic { .. } => Vec::new(),
    }
}

/// The locals only a body's landing-pad code names: the values a pending
/// deferred expression makes while a fault unwinds the frame.
fn pad_only_locals(body: &Body) -> std::collections::HashSet<Local> {
    let Some(pads) = crate::lower::builder::unwind::UnwindPads::of(body) else {
        return std::collections::HashSet::new();
    };
    let mut outside = std::collections::HashSet::new();
    for block in body
        .blocks
        .iter()
        .filter(|b| !pads.pad_code.contains(&b.id))
    {
        for stmt in &block.stmts {
            outside.extend(crate::lower::builder::unwind::statement_locals(stmt));
        }
        outside.extend(terminator_mentions(&block.terminator));
    }
    pads.pad_locals(body)
        .into_iter()
        .filter(|local| !outside.contains(local))
        .collect()
}

/// The locals a terminator names.
fn terminator_mentions(terminator: &Terminator) -> Vec<Local> {
    let mut out = Vec::new();
    let mut operand = |op: &Operand| {
        if let Operand::Copy(place) = op {
            out.push(place.local);
        }
    };
    match terminator {
        Terminator::SwitchInt { discriminant, .. } => operand(discriminant),
        Terminator::Call {
            callee,
            args,
            destination,
            ..
        } => {
            operand(callee);
            args.iter().for_each(&mut operand);
            out.push(destination.local);
        }
        Terminator::Assert { cond, .. } => operand(cond),
        Terminator::Drop { place, .. } => out.push(place.local),
        Terminator::Goto { .. }
        | Terminator::Return
        | Terminator::Resume
        | Terminator::Unreachable
        | Terminator::Panic { .. } => {}
    }
    out
}

/// `callees` names the user functions' `&mut` parameters: MIR hands a whole
/// aggregate local to one as the bare local, so the argument is a write of
/// it only by the callee's signature.
pub(crate) fn insert_rc_releases(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    callees: &crate::opt::CalleeParams,
) {
    let n_locals = body.locals.len();
    if n_locals == 0 {
        return;
    }
    let arity = body.arity as usize;
    let lent = lent_slot_flags(body);

    // An RC-managed local that is neither the return slot (0) nor a
    // parameter (1..=arity). `i > arity` excludes both.
    // Region-owned locals are excluded everywhere: their values are freed
    // wholesale at `arena_pop`, so emitting a retain/release would touch
    // freed memory after the pop.
    let is_rc = |i: usize| {
        i > arity && i < n_locals && tcx.is_rc_managed(body.locals[i].ty) && !body.locals[i].region
    };
    let rc_operand = |op: &Operand| -> Option<Local> {
        if let Operand::Copy(p) = op
            && p.projection.is_empty()
            && (p.local.0 as usize) < n_locals
            && tcx.is_rc_managed(body.locals[p.local.0 as usize].ty)
            && !body.locals[p.local.0 as usize].region
        {
            Some(p.local)
        } else {
            None
        }
    };
    // A bare `Vec`/`[T]` operand is not RC-managed, but its buffer has an
    // independent reference count. Every container insertion therefore mints
    // the container's share before the call; the source's ordinary cleanup
    // remains in place. This explicit two-owner state handles overwrite,
    // removal, and every early exit without relying on a leak-prone drop
    // suppression pass.
    let iter_operand = |op: &Operand| -> Option<Local> {
        if let Operand::Copy(p) = op
            && p.projection.is_empty()
            && (p.local.0 as usize) < n_locals
            && matches!(
                tcx.kind_of(body.locals[p.local.0 as usize].ty),
                gossamer_types::TyKind::Iterator(_)
            )
            && !body.locals[p.local.0 as usize].region
        {
            Some(p.local)
        } else {
            None
        }
    };
    let vec_operand = |op: &Operand| -> Option<Local> {
        if let Operand::Copy(p) = op
            && p.projection.is_empty()
            && (p.local.0 as usize) < n_locals
            && matches!(
                tcx.kind_of(body.locals[p.local.0 as usize].ty),
                gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
            )
            && !body.locals[p.local.0 as usize].region
        {
            Some(p.local)
        } else {
            None
        }
    };
    // RC-managed field slots of a by-value aggregate (struct / tuple), as
    // (field_index, is_weak). In the LLVM backend such aggregates are stack
    // slots with no heap teardown, so the RC fields they retain at
    // construction/copy must be released when the local dies.
    let agg_rc_fields = |ty: Ty| -> AggFieldPaths { aggregate_rc_field_paths(tcx, ty) };
    // (No early-out on `is_rc` locals alone: a function may only copy a
    // borrowed RC *parameter* into its return slot - e.g. `fn id(t: Tree)
    // -> Tree { t }` - which still needs a return-copy retain. The
    // empty-work check after collecting retain/release sites handles the
    // genuine no-op case.)

    // Retain sites within statement sequences: `(block, stmt_idx,
    // local, count)` - insert `count` retains of `local` just after the
    // statement. Collected first, applied after the release edits so
    // statement indices stay valid.
    // Self-accumulation copy-backs from the in-place string builder:
    // `tmp = gos_rt_str_concat_drop_a(s, frag)` (a block's Call terminator)
    // whose result is copied straight back - `s = Copy(tmp)` as the first
    // statement of the successor block. `concat_drop_a` consumes `s`'s old
    // buffer (appends in place, or reallocates and frees it) and returns the
    // new one, so this copy-back is a move that *replaces* `s`: it must NOT
    // retain `tmp` (that would drive the reused buffer's count above 1 and
    // force every append onto the copy-on-write path - O(n^2)) and must NOT
    // release the old `s` (already owned/freed by the call - double-free).
    // The `(succ_block, 0)` of each such copy-back is recorded here.
    let mut copyback_sites: std::collections::HashSet<(usize, usize)> =
        std::collections::HashSet::new();
    for block in &body.blocks {
        if let Terminator::Call {
            callee,
            args,
            destination,
            target: Some(succ),
        } = &block.terminator
            && matches!(callee, Operand::Const(ConstValue::Str(n)) if is_self_consuming_append(n))
            && destination.projection.is_empty()
            && let Some(Operand::Copy(arg0)) = args.first()
        {
            // The self-consuming append accumulator is `arg0` - a bare local
            // (`acc`) or a `&mut String` deref place (`*s`). The copy-back
            // stores `tmp` straight back into that same place; recognising it
            // (by matching both the local AND the projection) keeps the
            // accumulator off the retain-of-result / release-of-old paths.
            let (tmp, succ_idx) = (destination.local, succ.0 as usize);
            if succ_idx >= body.blocks.len() {
                continue;
            }
            // The accumulator arrives either as the call's own answer or as
            // the payload of the carrier it answers, so the copy-back is the
            // successor's first statement or the one after the extraction.
            let stmts = &body.blocks[succ_idx].stmts;
            let (source, copy_at) = match stmts.first().map(|s| &s.kind) {
                Some(StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, args },
                }) if *name == "gos_rt_result_payload"
                    && place.projection.is_empty()
                    && matches!(args.first(), Some(Operand::Copy(c)) if c.local == tmp
                        && c.projection.is_empty()) =>
                {
                    (place.local, 1)
                }
                _ => (tmp, 0),
            };
            if let Some(stmt) = stmts.get(copy_at)
                && let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(src)),
                } = &stmt.kind
                && place.local == arg0.local
                && place.projection == arg0.projection
                && src.local == source
                && src.projection.is_empty()
            {
                copyback_sites.insert((succ_idx, copy_at));
            }
        }
    }
    // Post-call reload of a `&mut String` writeback (`L = *R`, where `R` is the
    // `&mut String` ref produced for the call): a copy-back, not a fresh
    // reassignment. The callee already released the value `L` previously held
    // (its `*R = …` displaced it through the slot), so the release-before-
    // reassignment that would otherwise fire for `L` must be suppressed - else
    // it double-frees. The reload itself takes no retain (its source is a
    // borrowed deref), so adding it here only cancels the spurious release.
    // A copy-back's reference is the `&mut L` taken for the call; any other
    // `L = *R` copies a value out of somewhere else and keeps its retain.
    let referents: std::collections::HashMap<Local, Local> = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                place: reference,
                rvalue: Rvalue::Ref {
                    place: referent, ..
                },
            } if reference.projection.is_empty() && referent.projection.is_empty() => {
                Some((reference.local, referent.local))
            }
            _ => None,
        })
        .collect();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && (src.local.0 as usize) < n_locals
                && matches!(src.projection.as_slice(), [crate::ir::Projection::Deref])
                && referents.get(&src.local) == Some(&place.local)
                && matches!(
                    tcx.kind_of(body.locals[src.local.0 as usize].ty),
                    gossamer_types::TyKind::Ref { inner, .. }
                        if matches!(tcx.kind_of(*inner), gossamer_types::TyKind::String)
                            || tcx.mut_ref_names_variable(*inner)
                )
            {
                copyback_sites.insert((bi, si));
            }
        }
    }

    // Locals this body already releases. `insert_drops_at_returns` runs before
    // this pass, so its frees are the record of which locals the frame still
    // owns a share of.
    let vec_released: std::collections::HashSet<u32> = body
        .blocks
        .iter()
        .flat_map(|b| b.stmts.iter())
        .filter_map(|stmt| {
            let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &stmt.kind
            else {
                return None;
            };
            if *name != "gos_rt_vec_free" {
                return None;
            }
            match args.first() {
                Some(Operand::Copy(p)) if p.projection.is_empty() => Some(p.local.0),
                _ => None,
            }
        })
        .collect();
    // Tables this body already releases, each with the call that takes a share
    // of one. The release names the table: one built in place has no type of
    // its own.
    let mut table_shares: HashMap<u32, &'static str> = body
        .blocks
        .iter()
        .flat_map(|b| b.stmts.iter())
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } => {
                let share = match *name {
                    "gos_rt_map_free" => "gos_rt_map_retain",
                    "gos_rt_set_free" => "gos_rt_set_retain",
                    "gos_rt_deque_free" => "gos_rt_deque_retain",
                    "gos_rt_vec_free" => "gos_rt_vec_retain",
                    _ => return None,
                };
                match args.first() {
                    Some(Operand::Copy(p)) if p.projection.is_empty() => Some((p.local.0, share)),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect();
    let mut retain_sites: Vec<(usize, usize, Local, usize)> = Vec::new();
    // Extraction retains kept because the binding they feed is stored into an
    // aggregate, as `(block, stmt, payload, binding)`.
    let mut stored_extraction_retains: Vec<(usize, usize, Local, Local)> = Vec::new();
    // `gos_rt_result_new` payload mints this pass may still owe, decided once
    // the release schedule is known.
    let mut carrier_vec_sites: Vec<(usize, usize, Local)> = Vec::new();
    let kept_carriers = bare_copies(body);
    // Retains to emit at the end of a block (just before a consuming
    // terminator call), `(block, local)`.
    let mut terminator_retains: Vec<(usize, Local)> = Vec::new();
    // The same, for a by-value aggregate argument: a struct's heap fields are
    // counted per binding rather than through the aggregate, and the
    // aggregate the container stores names no children of its own, so the
    // container's share is one retain per RC field.
    let mut terminator_field_retains: Vec<(usize, Local, Vec<u32>, FieldRcKind)> = Vec::new();
    // By-value enum locals loaded from a container slot the CONTAINER
    // still owns (`row[i]` via `gos_rt_vec_get_i128`, `xs.first()`,
    // `xs.last()`): their payload word is an interior borrow of the
    // vec's element, not the transferred single reference a consumed
    // `Result` hands to `?` / `unwrap()`. A `String` payload extracted
    // from one of these must RETAIN (the binding takes its own share;
    // the vec's `elem_kind` deep-free keeps the vec's), never move -
    // moving released the vec's only share and the deep-free at
    // `gos_rt_vec_free` then double-freed it.
    let mut borrowed_enum_src = borrowed_carriers(body);
    // A carrier the payload walk emptied right after an extraction held a
    // share of its own (`own_carrier_payloads` took it where the carrier was
    // read out of its slot), and the extraction handed that share over. Its
    // payload is the binding's, not a borrow of the slot.
    for block in &body.blocks {
        for pair in block.stmts.windows(2) {
            if let [
                Statement {
                    kind:
                        StatementKind::Assign {
                            rvalue: Rvalue::CallIntrinsic { name, args },
                            ..
                        },
                    ..
                },
                Statement {
                    kind:
                        StatementKind::Assign {
                            place: emptied,
                            rvalue:
                                Rvalue::CallIntrinsic {
                                    name: empty_name,
                                    args: empty_args,
                                },
                        },
                    ..
                },
            ] = pair
                && *name == "gos_rt_result_payload"
                && *empty_name == "gos_rt_result_new"
                && matches!(
                    empty_args.as_slice(),
                    [
                        Operand::Const(ConstValue::Int(1)),
                        Operand::Const(ConstValue::Int(0))
                    ]
                )
                && emptied.projection.is_empty()
                && matches!(args.first(), Some(Operand::Copy(c))
                    if c.projection.is_empty() && c.local == emptied.local)
                && (emptied.local.0 as usize) < n_locals
            {
                borrowed_enum_src[emptied.local.0 as usize] = false;
            }
        }
    }
    let enum_arg_is_borrowed = |args: &[Operand]| -> bool {
        matches!(
            args.first(),
            Some(Operand::Copy(p))
                if p.projection.is_empty()
                    && (p.local.0 as usize) < n_locals
                    && borrowed_enum_src[p.local.0 as usize]
        )
    };
    // Whether the carrier an extraction reads is one this frame built rather
    // than one it was handed.
    //
    // A carrier PARAMETER is the caller's value - the frame receives the two
    // words, not a share of what the payload points at - so the payload is a
    // borrow and stays the caller's to release. Only a carrier the frame
    // itself constructed hands its payload over.
    let carrier_is_frame_owned = |args: &[Operand]| -> bool {
        matches!(
            args.first(),
            Some(Operand::Copy(p))
                if p.projection.is_empty() && (p.local.0 as usize) > arity
        )
    };
    // Word-slot element loads out of a vec the CONTAINER still owns: the
    // `gos_rt_vec_get_i64` destination of a for-loop / index read. When the
    // loop lowering's element-type pin did not reach (`for s in
    // strings::split(...)` - a free-call iter expression), the destination
    // local is typed i64 and `rc_operand` cannot see the String underneath,
    // so the copy into a String-typed binding neither mints a share nor
    // schedules a release. The binding's release (or the caller's, when the
    // value is returned) then collides with the vec's `elem_kind` deep-free
    // - a double free. The retain/owned arms below mint a share for any
    // String-typed binding copied from one of these destinations, mirroring
    // the `borrowed_enum_src` extraction contract.
    let mut borrowed_word_elem_src = vec![false; n_locals];
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
            && matches!(
                name.as_str(),
                "gos_rt_vec_get_i64" | "gos_rt_vec_get_i64_unchecked"
            )
        {
            borrowed_word_elem_src[destination.local.0 as usize] = true;
        }
    }
    let is_string_local = |l: Local| -> bool {
        (l.0 as usize) < n_locals
            && matches!(
                tcx.kind_of(body.locals[l.0 as usize].ty),
                gossamer_types::TyKind::String
            )
    };
    // Locals holding a `String` payload freshly extracted from a consumed
    // by-value `Result`/`Option` (`f()?`, `r.unwrap()`). The extraction yields
    // the single owning reference the enum held, so copying it into the binding
    // (`let s = f()?`) must MOVE rather than retain - a retain there leaves the
    // extracted reference dangling once the binding is released (a leak).
    // Restricted to `String` payloads: an aggregate (`Adt`) payload carries
    // nested-RC fields whose release is balanced by the copy retain, so moving
    // it would double-free (the `from_json -> Config` path).
    let mut extraction_results = vec![false; n_locals];
    // Locals whose every whole-local assignment is a CONSTANT (the
    // tagged-null unit-variant representation, null-outs): such values
    // are immortal-by-construction - retaining/releasing them is a
    // guaranteed runtime no-op, so skip emitting the calls at all.
    let mut saw_const_assign = vec![false; n_locals];
    let mut saw_other_assign = vec![false; n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
            {
                // Only INTEGER constants qualify: the tagged-null
                // unit-variant representation and null-outs. A string
                // literal is a real heap-shaped value whose holders
                // retain it - eliding those desynchronizes the
                // accounting.
                if matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(_)))) {
                    saw_const_assign[place.local.0 as usize] = true;
                } else {
                    saw_other_assign[place.local.0 as usize] = true;
                }
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
        {
            saw_other_assign[destination.local.0 as usize] = true;
        }
    }
    // Parameters and the return slot receive their values from the
    // caller - never const-only, regardless of body-local assignments.
    let const_init_only: Vec<bool> = (0..n_locals)
        .map(|i| i > body.arity as usize && saw_const_assign[i] && !saw_other_assign[i])
        .collect();

    // Locals stored into a heap aggregate (`gos_store` value argument). The
    // store gives the aggregate a reference; the copy that fed the store is
    // therefore load-bearing (extract -> retain -> store keeps one, the binding
    // release drops back to one). Such a binding must NOT have its retain
    // skipped, or the aggregate's later release double-frees (the synthesized
    // `from_json` parses a field String and stores it into the struct).
    let mut stored_into_aggregate = vec![false; n_locals];
    {
        use gossamer_types::TyKind;
        // A reference-counted payload - a `String`, a payload-bearing enum
        // node, a closure - or one left unresolved as `Var` (the nested `?` in
        // a function whose own return type doesn't pin the Ok type, so
        // inference never settles the extraction local). The carrier is two
        // words by value and releases nothing, so its share is the one the
        // extraction hands over whatever the payload's shape; a payload that
        // goes on into an aggregate keeps its retain through the transitive
        // `stored_into_aggregate` gate.
        let is_rc_payload = |l: Local| {
            (l.0 as usize) < n_locals
                && (tcx.is_rc_managed(body.locals[l.0 as usize].ty)
                    || matches!(tcx.kind_of(body.locals[l.0 as usize].ty), TyKind::Var(_)))
        };
        let mark_stored = |op: &Operand, set: &mut [bool]| {
            if let Operand::Copy(p) = op
                && p.projection.is_empty()
                && (p.local.0 as usize) < n_locals
            {
                set[p.local.0 as usize] = true;
            }
        };
        // A carrier copied to or from another binding keeps its payload share
        // through an extraction (`own_carrier_payloads` gives it back), so
        // reading the payload out of one hands nothing over.
        let carrier_aliases = bare_copies(body);
        let carrier_is_aliased = |args: &[Operand]| {
            matches!(args.first(), Some(Operand::Copy(p))
                if p.projection.is_empty()
                    && (p.local.0 as usize) < n_locals
                    && (carrier_aliases.sourced[p.local.0 as usize]
                        || carrier_aliases.target[p.local.0 as usize]
                        || carrier_aliases.extracted_twice[p.local.0 as usize]))
        };
        for block in &body.blocks {
            for stmt in &block.stmts {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                match rvalue {
                    Rvalue::CallIntrinsic { name, args } => {
                        // Borrowed-slot extractions are NOT moves - see
                        // `borrowed_enum_src`.
                        if *name == "gos_rt_result_payload"
                            && place.projection.is_empty()
                            && is_rc_payload(place.local)
                            && !enum_arg_is_borrowed(args)
                            && carrier_is_frame_owned(args)
                            && !carrier_is_aliased(args)
                        {
                            extraction_results[place.local.0 as usize] = true;
                        }
                        // `gos_store` (object field write) and `gos_rt_result_new`
                        // (`Ok`/`Some` payload) both take ownership of the value
                        // argument; the copy feeding them keeps its retain.
                        let stored_args: &[Operand] = if *name == "gos_store" {
                            args.get(2).map(std::slice::from_ref).unwrap_or(&[])
                        } else if *name == "gos_rt_result_new" {
                            args
                        } else {
                            &[]
                        };
                        for op in stored_args {
                            mark_stored(op, &mut stored_into_aggregate);
                        }
                    }
                    // Struct / tuple / enum construction owns each operand.
                    Rvalue::Aggregate { operands, .. } if !lent[place.local.0 as usize] => {
                        for op in operands {
                            mark_stored(op, &mut stored_into_aggregate);
                        }
                    }
                    _ => {}
                }
            }
            // Consumed arguments need an owning share even when their source
            // is a stable parameter or a borrowed enum child.
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } = &block.terminator
                && is_consuming_call(name)
            {
                for arg in args.iter().skip(first_consumed_arg(name)) {
                    mark_stored(arg, &mut stored_into_aggregate);
                }
            }
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                args,
                ..
            } = &block.terminator
                && matches!(
                    name.as_str(),
                    "gos_rt_option_unwrap" | "gos_rt_result_unwrap"
                )
                && destination.projection.is_empty()
                && is_rc_payload(destination.local)
                && !enum_arg_is_borrowed(args)
            {
                extraction_results[destination.local.0 as usize] = true;
            }
        }
        // Propagate "stored" backward through `dest = Copy(src)` edges: a value
        // copied into a binding that is itself stored is also (transitively)
        // stored, so its own copy retain is load-bearing. This catches the
        // multi-hop flow the synthesized `from_json` uses (parse a field String,
        // copy it through temporaries, then place it in the result struct).
        let copy_edges: Vec<(usize, usize)> = body
            .blocks
            .iter()
            .flat_map(|b| &b.stmts)
            .filter_map(|stmt| {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(p)),
                } = &stmt.kind
                    && place.projection.is_empty()
                    && p.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                    && (p.local.0 as usize) < n_locals
                {
                    Some((place.local.0 as usize, p.local.0 as usize))
                } else {
                    None
                }
            })
            .collect();
        let mut changed = true;
        while changed {
            changed = false;
            for &(dest, src) in &copy_edges {
                if stored_into_aggregate[dest] && !stored_into_aggregate[src] {
                    stored_into_aggregate[src] = true;
                    changed = true;
                }
            }
        }
    }
    // Locals that VIEW a child slot of an enum node the frame does not own:
    // the node is a parameter, so the caller holds it for the whole call and
    // nothing here reassigns or releases it. Every use of the view is inside
    // that lifetime, so the binder needs no share of its own - which is what
    // a traversal written against a reference got for free. Minting one
    // anyway costs a retain/release pair per node, and the release decrements
    // a live node to a non-zero count, which is the cycle collector's
    // definition of a candidate root: a read-only walk of an acyclic tree
    // would fill the candidate buffer with the whole tree.
    let enum_child_borrow = {
        let mut stable_param = vec![false; n_locals];
        for i in 1..=(body.arity as usize).min(n_locals.saturating_sub(1)) {
            stable_param[i] = true;
        }
        let mut disqualified = vec![false; n_locals];
        let mut copy_edges: Vec<(usize, usize)> = Vec::new();
        for block in &body.blocks {
            for stmt in &block.stmts {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                // A write through a projection reaches the pointee's storage,
                // so the base is more than a view of it.
                if !place.projection.is_empty() {
                    if (place.local.0 as usize) < n_locals {
                        disqualified[place.local.0 as usize] = true;
                    }
                    continue;
                }
                // A mutable borrow writes the local it borrows.
                if let Rvalue::Ref {
                    mutable: true,
                    place: borrowed,
                } = rvalue
                    && (borrowed.local.0 as usize) < n_locals
                {
                    disqualified[borrowed.local.0 as usize] = true;
                    stable_param[borrowed.local.0 as usize] = false;
                }
                if (place.local.0 as usize) >= n_locals {
                    continue;
                }
                let i = place.local.0 as usize;
                // A parameter the body writes to is no longer the caller's
                // value for the rest of the frame.
                stable_param[i] = false;
                match rvalue {
                    // A boxed aggregate payload is copied out of its box with
                    // a share of each counted field, so its binding is no view.
                    Rvalue::CallIntrinsic { name, .. }
                        if *name == "gos_enum_load"
                            && tcx.is_boxed_payload_binding(body.locals[i].ty) =>
                    {
                        disqualified[i] = true;
                    }
                    Rvalue::CallIntrinsic { name, args }
                        if matches!(
                            *name,
                            "gos_enum_load" | "gos_enum_slot_ptr" | "gos_enum_word_addr"
                        ) =>
                    {
                        match args.first() {
                            Some(Operand::Copy(src)) if src.projection.is_empty() => {
                                copy_edges.push((i, src.local.0 as usize));
                            }
                            _ => disqualified[i] = true,
                        }
                    }
                    Rvalue::Use(Operand::Copy(src)) if src.projection.is_empty() => {
                        copy_edges.push((i, src.local.0 as usize));
                    }
                    _ => disqualified[i] = true,
                }
            }
            if let Terminator::Call {
                callee,
                args,
                destination,
                ..
            } = &block.terminator
            {
                if (destination.local.0 as usize) < n_locals {
                    disqualified[destination.local.0 as usize] = true;
                    stable_param[destination.local.0 as usize] = false;
                }
                // A local handed to a `&mut` parameter is written by the
                // callee, so it is neither a view nor the caller's value.
                for (n, arg) in args.iter().enumerate() {
                    if let Operand::Copy(src) = arg
                        && (src.local.0 as usize) < n_locals
                        && callees.takes_mut(callee, n)
                    {
                        disqualified[src.local.0 as usize] = true;
                        stable_param[src.local.0 as usize] = false;
                    }
                }
            }
        }
        // A view stored into a field, an element, or a static, or handed to the
        // caller, outlives the node it came from and owns its own share.
        for block in &body.blocks {
            for stmt in &block.stmts {
                let stored = match &stmt.kind {
                    StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Use(op),
                    } if place.local == Local::RETURN || !place.projection.is_empty() => op,
                    StatementKind::StaticStore { value, .. } => value,
                    _ => continue,
                };
                if let Operand::Copy(src) = stored
                    && src.projection.is_empty()
                    && (src.local.0 as usize) < n_locals
                {
                    disqualified[src.local.0 as usize] = true;
                }
            }
        }
        for i in 0..n_locals {
            if stored_into_aggregate[i] {
                disqualified[i] = true;
            }
        }
        // A local a walk starts from is as stable as a parameter once the
        // body stops writing it: see `stable_local_roots`. It stays a root only
        // while a cursor walks its children: some view of it is reassigned
        // from a child loaded out of itself. Any other copy of it keeps the
        // share, and the move, it had.
        let mut roots = stable_local_roots(body, tcx);
        let views_from = |roots: &[bool]| {
            let mut stable = stable_param.clone();
            for (i, root) in roots.iter().enumerate() {
                stable[i] |= *root;
            }
            // A view is a local whose every definition copies a still-stable
            // parameter or root, or another view. A local also given a value
            // of its own (`acc = make(acc)` in a loop) owns what it holds.
            // Starting with every candidate and dropping any with another
            // source keeps a cursor walk, whose copies form a cycle, a view.
            let arity = body.arity as usize;
            let mut view = vec![false; n_locals];
            for &(dest, src) in &copy_edges {
                if src != dest && dest > arity && !disqualified[dest] {
                    view[dest] = true;
                }
            }
            let mut changed = true;
            while changed {
                changed = false;
                for &(dest, src) in &copy_edges {
                    if src == dest || !view[dest] {
                        continue;
                    }
                    if !(stable[src] || view[src]) {
                        view[dest] = false;
                        changed = true;
                    }
                }
            }
            view
        };
        let view = loop {
            let view = views_from(&roots);
            let mut dropped = false;
            for h in 0..n_locals {
                if roots[h] && !walks_a_cursor(h, &view, &copy_edges) {
                    roots[h] = false;
                    dropped = true;
                }
            }
            if !dropped {
                break view;
            }
        };
        let used_roots: Vec<Local> = copy_edges
            .iter()
            .filter(|&&(dest, src)| roots[src] && view[dest])
            .map(|&(_, src)| Local(src as u32))
            .collect();
        (view, used_roots)
    };
    let (enum_child_borrow, view_roots) = enum_child_borrow;
    for root in view_roots {
        if !body.view_roots.contains(&root) {
            body.view_roots.push(root);
        }
    }

    // Copies out of an extraction result that took no retain because they
    // move the value: `(block, statement, source)`. Move elision decides
    // whether each really is a move, the way it does for every other copy.
    let mut extraction_moves: Vec<(usize, usize, Local)> = Vec::new();
    // A sequence the frame only views - a parameter, one `gos_load` reads
    // out of an object such as a closure's captures, or an element a
    // sequence still holds - followed back through the bare copies that bind
    // it. Its storage stays with its holder, so a
    // copy into the return slot mints the caller's share. A binding of a
    // parameter is left out: the parameter-read pass mints its share.
    let viewed_sequence = {
        let is_sequence = |l: usize| {
            matches!(
                tcx.kind_of(body.locals[l].ty),
                gossamer_types::TyKind::Vec(_)
                    | gossamer_types::TyKind::Slice(_)
                    | gossamer_types::TyKind::Array {
                        len: gossamer_types::ArrayLen::Param(_),
                        ..
                    }
            )
        };
        let mut copied_from: Vec<Option<usize>> = vec![None; n_locals];
        let mut writes = vec![0u32; n_locals];
        let mut loaded = vec![false; n_locals];
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign { place, rvalue } = &stmt.kind
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                    && !matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0))))
                {
                    let d = place.local.0 as usize;
                    writes[d] += 1;
                    if let Rvalue::Use(Operand::Copy(src)) = rvalue
                        && src.projection.is_empty()
                        && (src.local.0 as usize) < n_locals
                    {
                        copied_from[d] = Some(src.local.0 as usize);
                    }
                    // A `static mut` keeps the sequence a read of it names,
                    // as an object keeps one its field read names.
                    if matches!(rvalue, Rvalue::StaticLoad(_)) {
                        loaded[d] = true;
                    }
                    // An array keeps the sequence `rows[i]` names.
                    if let Rvalue::Use(Operand::Copy(src)) = rvalue
                        && src
                            .projection
                            .iter()
                            .any(|step| matches!(step, crate::ir::Projection::Index(_)))
                    {
                        loaded[d] = true;
                    }
                }
            }
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                ..
            } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_locals
            {
                let d = destination.local.0 as usize;
                writes[d] += 1;
                loaded[d] = name == "gos_load" || borrowed_word_elem_src[d];
            }
        }
        let mut viewed = vec![false; n_locals];
        for (l, slot) in viewed.iter_mut().enumerate().skip(1) {
            let mut at = l;
            for _ in 0..n_locals {
                if !is_sequence(at) {
                    break;
                }
                if (1..=arity).contains(&at) {
                    *slot = at == l;
                    break;
                }
                if writes[at] == 1 && loaded[at] {
                    *slot = true;
                    break;
                }
                match copied_from[at] {
                    Some(src) if writes[at] == 1 && src != at => at = src,
                    _ => break,
                }
            }
        }
        viewed
    };
    for (block_idx, block) in body.blocks.iter().enumerate() {
        for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            match rvalue {
                // New binding/alias to an RC value (covers `RETURN =
                // Copy(x)`, which mints the caller's reference).
                Rvalue::Use(op) => {
                    // Skip the retain only for a by-value enum-payload extraction
                    // moved into a binding that is NOT itself stored into an
                    // aggregate. A stored binding keeps the retain (the store
                    // consumes one reference, the binding release drops the
                    // other) - see `stored_into_aggregate`. A `Weak` payload is
                    // the exception: a weak-field store mints the field its own
                    // share instead of consuming the binding's, so the kept
                    // retain would leave the lend share with no releaser. The
                    // binding takes the lend share over and its death release
                    // gives it back.
                    let stored_binding = place.projection.is_empty()
                        && stored_into_aggregate[place.local.0 as usize];
                    let skip_extraction_move = rc_operand(op).is_some_and(|l| {
                        extraction_results[l.0 as usize]
                            && (!stored_binding || tcx.is_weak_ty(body.locals[l.0 as usize].ty))
                    });
                    // A bare copy into a reference local is an alias and
                    // mints nothing. A projected store through one reaches
                    // the pointee's own storage - a field of the borrowed
                    // aggregate - so the aggregate gains the share the way a
                    // field store on an owned local does.
                    let ref_alias = place.projection.is_empty()
                        && matches!(
                            tcx.kind_of(body.locals[place.local.0 as usize].ty),
                            gossamer_types::TyKind::Ref { .. }
                        );
                    // A view of a node the caller holds needs no share; see
                    // `enum_child_borrow`.
                    let borrowed_view =
                        place.projection.is_empty() && enum_child_borrow[place.local.0 as usize];
                    if skip_extraction_move
                        && let Some(l) = rc_operand(op)
                        && !copyback_sites.contains(&(block_idx, stmt_idx))
                        && !ref_alias
                        && !borrowed_view
                    {
                        extraction_moves.push((block_idx, stmt_idx, l));
                    }
                    if let Some(l) = rc_operand(op)
                        && !copyback_sites.contains(&(block_idx, stmt_idx))
                        && !skip_extraction_move
                        && !ref_alias
                        && !borrowed_view
                    {
                        retain_sites.push((block_idx, stmt_idx, l, 1));
                        // The binding this extraction feeds keeps the share
                        // only while it has a release to give it back with.
                        // Whether it does is settled once move elision has
                        // run, so the pairing is checked there.
                        if extraction_results[l.0 as usize]
                            && place.projection.is_empty()
                            && stored_into_aggregate[place.local.0 as usize]
                        {
                            stored_extraction_retains.push((block_idx, stmt_idx, l, place.local));
                        }
                    }
                    // A String-typed binding copied from an untyped borrowed
                    // word-slot element (see `borrowed_word_elem_src`): mint
                    // the binding's share here - the vec's deep-free keeps
                    // the container's. `rc_operand` is None for these (the
                    // source local is typed i64), so this never doubles the
                    // retain above.
                    if rc_operand(op).is_none()
                        && let Operand::Copy(p) = op
                        && p.projection.is_empty()
                        && (p.local.0 as usize) < n_locals
                        && borrowed_word_elem_src[p.local.0 as usize]
                        && place.projection.is_empty()
                        && is_string_local(place.local)
                        && !copyback_sites.contains(&(block_idx, stmt_idx))
                    {
                        retain_sites.push((block_idx, stmt_idx, p.local, 1));
                    }
                    // A deref-load of an RC-pointee `&`/`&mut` param straight
                    // into the return slot (`fn take(s: &mut String) -> String
                    // { *s }` lowers to `_0 = Copy(_1)` with `_1: &mut String`,
                    // the deref folded into a bare copy by type coercion). The
                    // load mints the caller's reference to the pointee, but
                    // `rc_operand` is None here (the source local is a `Ref`,
                    // not RC-managed), so retain the value now in the return
                    // slot - matching the reference the caller receives and
                    // releases. Gated on the return slot itself so a deref-load
                    // into an ordinary local (a borrow, or copied onward into
                    // the return where the onward copy already retains) is left
                    // alone. Excludes the `[Deref]` writeback-reload shape,
                    // which the writeback recognizer routes through
                    // `copyback_sites`.
                    if rc_operand(op).is_none()
                        && place.local == Local::RETURN
                        && place.projection.is_empty()
                        && (place.local.0 as usize) < n_locals
                        && tcx.is_rc_managed(body.locals[place.local.0 as usize].ty)
                        && let Operand::Copy(src) = op
                        && src.projection.is_empty()
                        && (src.local.0 as usize) < n_locals
                        && matches!(
                            tcx.kind_of(body.locals[src.local.0 as usize].ty),
                            gossamer_types::TyKind::Ref { inner, .. }
                                if tcx.is_rc_managed(*inner)
                        )
                        && !copyback_sites.contains(&(block_idx, stmt_idx))
                    {
                        retain_sites.push((block_idx, stmt_idx, place.local, 1));
                    }
                    // A vec-carried sequence the frame only views - a
                    // parameter, or one read out of an object - returned by
                    // value: the caller books a free for every
                    // container-returning call (`inferred_free`), so the
                    // return must mint the caller's share. Covers `Vec` /
                    // `[T]` and the const-generic `[T; N]` (Param-length
                    // arrays are coerced through `gos_rt_vec_from_arr` at
                    // every call site); a concrete-length array parameter
                    // is slot-copied inline and stays out.
                    if place.local == Local::RETURN
                        && place.projection.is_empty()
                        && let Operand::Copy(src) = op
                        && src.projection.is_empty()
                        && (src.local.0 as usize) < n_locals
                        && viewed_sequence[src.local.0 as usize]
                        && !copyback_sites.contains(&(block_idx, stmt_idx))
                    {
                        retain_sites.push((block_idx, stmt_idx, src.local, 1));
                    }
                }
                // Storing an RC child into a heap object - the object
                // gains a reference (released via its type-meta on free).
                Rvalue::CallIntrinsic { name, args } if *name == "gos_store" => {
                    if let Some(l) = args.get(2).and_then(&rc_operand) {
                        retain_sites.push((block_idx, stmt_idx, l, 1));
                    }
                }
                // `dest = gos_enum_tag(src, disc)` is an IDENTITY alias of
                // the same allocation (the tag bits live in the pointer):
                // ownership-wise it is `dest = Copy(src)` - retain the
                // source (move elision transfers instead when this is its
                // only read).
                Rvalue::CallIntrinsic { name, args } if *name == "gos_enum_tag" => {
                    if let Some(l) = args.first().and_then(&rc_operand) {
                        retain_sites.push((block_idx, stmt_idx, l, 1));
                    }
                }
                // Wrapping a heap value into a `Result` or `Option`
                // (`Ok(v)` / `Err(v)` / `Some(v)`). The carrier takes the
                // reference out - it flows into the return, or `unwrap` /
                // `?` hands it to whoever takes the payload - so the
                // payload is acquired here. Without this, `Ok(J::Obj(ps))`
                // released the enum payload while the returned Result
                // still pointed at it, dropping a node from every
                // `self.parse()?`-built tree.
                //
                // A `Vec` payload counts the same way. It carries no RC
                // header, so it is reached through the vec allocator's own
                // count rather than `rc_operand` - and without its share,
                // `Some(v).unwrap()` left one reference with two owners,
                // the binding it came from and the binding it was
                // unwrapped into, so the second release freed storage the
                // first had already returned.
                Rvalue::CallIntrinsic { name, args } if *name == "gos_rt_result_new" => {
                    if let Some(l) = args.get(1).and_then(rc_operand) {
                        retain_sites.push((block_idx, stmt_idx, l, 1));
                    } else if let Some(Operand::Copy(table)) = args.get(1)
                        && table.projection.is_empty()
                        && (table.local.0 as usize) < n_locals
                        && vec_operand(&args[1]).is_none()
                        && (table_payload_kind(tcx, body.locals[table.local.0 as usize].ty)
                            .is_some()
                            || table_shares.contains_key(&table.local.0)
                            || option_table_share(tcx, body.locals[place.local.0 as usize].ty)
                                .is_some())
                    {
                        // The frame, the caller for a parameter, or the
                        // container an element came from still frees its own
                        // share of the table.
                        let kept = copy_chain(&sole_copy_sources(body), table.local).any(|l| {
                            table_shares.contains_key(&l.0)
                                || (1..=arity).contains(&(l.0 as usize))
                                || answered_by_lending_call(body, l)
                        }) || read_out_of_a_holder(body, tcx, table.local);
                        // A table emptied right after the wrap was handed over.
                        let handed_over = matches!(
                            block.stmts.get(stmt_idx + 1).map(|next| &next.kind),
                            Some(StatementKind::Assign {
                                place,
                                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                            }) if place.projection.is_empty() && place.local == table.local
                        );
                        if kept && !handed_over {
                            if let Some(share) =
                                option_table_share(tcx, body.locals[place.local.0 as usize].ty)
                            {
                                table_shares.entry(table.local.0).or_insert(share);
                            }
                            retain_sites.push((block_idx, stmt_idx, table.local, 1));
                        }
                    } else if let Some(l) = args.get(1).and_then(vec_operand) {
                        // The carrier's share is only the frame's to mint when
                        // the frame still holds one to balance it. A payload
                        // built for the carrier and handed to the caller with it
                        // has no release scheduled (the drop pass, which has
                        // already run, moved it into the return), so minting
                        // here would leave a share nothing returns.
                        // A parameter's buffer is the caller's, which keeps
                        // and releases its own share, so the carrier mints
                        // one of its own exactly as returning the parameter
                        // whole does.
                        let parameter = (1..=arity).contains(&(l.0 as usize));
                        if vec_released.contains(&l.0)
                            || parameter
                            || lent_by_kept_carrier(body, &kept_carriers, arity, l)
                        {
                            retain_sites.push((block_idx, stmt_idx, l, 1));
                        } else {
                            // This pass schedules releases of its own, and a
                            // payload one of them covers needs the same mint.
                            // The set is only final once `releasable` is, so
                            // the site is settled after it below.
                            carrier_vec_sites.push((block_idx, stmt_idx, l));
                        }
                    }
                }
                // Aggregate fields / repeated elements - the
                // struct/tuple/array gains a reference per slot. Vec/Slice
                // operands count too: the owner's field-death free
                // (`FieldRcKind::Vec`) holds its own share, so the slot
                // must be minted here just like an RC slot.
                // An iterator operand is a handle whose holders share one
                // cursor: the slot takes a share, and the frame keeps the
                // release of the one it built.
                Rvalue::Aggregate { operands, .. } if !lent[place.local.0 as usize] => {
                    for op in operands {
                        if let Some(l) = rc_operand(op)
                            .or_else(|| vec_operand(op))
                            .or_else(|| iter_operand(op))
                        {
                            retain_sites.push((block_idx, stmt_idx, l, 1));
                        }
                    }
                }
                Rvalue::Repeat { value, count } => {
                    if let Some(l) = rc_operand(value).or_else(|| vec_operand(value)) {
                        retain_sites.push((block_idx, stmt_idx, l, *count as usize));
                    }
                }
                _ => {}
            }
        }
        if let Terminator::Call { callee, args, .. } = &block.terminator
            && let Operand::Const(ConstValue::Str(name)) = callee
            && is_consuming_call(name)
        {
            // arg0 is the container/channel/closure RECEIVER (borrowed, mutated
            // in place) - only the value argument(s) (arg1..) are consumed and
            // gain a stored reference. Retaining the receiver too (now that it
            // is RC-managed) would over-retain it and leak it.
            for (arg_idx, arg) in args.iter().enumerate().skip(first_consumed_arg(name)) {
                // Vec elements pushed into a Vec are handled by the dedicated
                // `insert_drops_at_returns` block below. Letting this generic
                // consuming-call path retain them too leaves the inner Vec at
                // rc=1 after both the local and outer Vec are freed.
                if is_element_push(name) && arg_idx == 1 && vec_operand(arg).is_some() {
                    continue;
                }
                // A keyed container mints its own share of a stored `Vec`
                // value inside the insert, so a second one minted here would
                // never be given back. An aggregate-keyed insert consumes its
                // key instead: the key's counted slots are folded into the
                // entry's bytes and their shares given back, so a `Vec` key
                // takes this frame's share the way any consumed argument does.
                let consumes_key = arg_idx == 1 && param_reads::consumes_aggregate_key(name);
                if name.starts_with("gos_rt_map_insert")
                    && !consumes_key
                    && vec_operand(arg).is_some()
                {
                    continue;
                }
                // A map of payload-enum, callable, or `Weak` values owns its
                // values the same way, so the insert mints the entry's share.
                if (name.starts_with("gos_rt_map_insert")
                    || name.starts_with("gos_rt_map_or_insert"))
                    && arg_idx >= 2
                    && let Some(l) = rc_operand(arg)
                    && (tcx.is_counted_node(body.locals[l.0 as usize].ty)
                        || tcx.is_weak_ty(body.locals[l.0 as usize].ty))
                {
                    continue;
                }
                if let Some(l) = rc_operand(arg).or_else(|| vec_operand(arg)) {
                    terminator_retains.push((block_idx, l));
                    continue;
                }
                // A heap is a counted vector the channel keeps, as it keeps a
                // `Vec`, while the sender's binding frees its own share.
                if param_reads::is_channel_send(name)
                    && let Operand::Copy(p) = arg
                    && p.projection.is_empty()
                    && (p.local.0 as usize) < n_locals
                    && !body.locals[p.local.0 as usize].region
                    && slots::handle_container(tcx, body.locals[p.local.0 as usize].ty)
                        == Some(slots::HandleContainer::Heap)
                {
                    terminator_retains.push((block_idx, p.local));
                    continue;
                }
                // A struct or tuple argument, for a container that keeps the
                // aggregate's own word rather than copying its slots: the
                // caller's binding releases the fields where it ends, so the
                // stored entry needs a share of each of them.
                if !stores_aggregate_by_pointer(name) {
                    continue;
                }
                // A keyed map copies an aggregate value into a
                // reference-counted blob. When the value type's structural
                // meta is registered, the blob's copy retains every heap
                // field itself and its release at the entry's death gives
                // each back - a share minted here would have no releaser. The
                // check is the same fact the backend's copy site reads, so
                // the two sides always agree; a route that never registered
                // the meta keeps the mint and degrades to a bounded leak
                // rather than an entry whose fields die under it. A channel
                // send boxes its aggregate the same way.
                if (name.starts_with("gos_rt_map_insert")
                    || name.starts_with("gos_rt_map_or_insert")
                    || name.starts_with("gos_rt_chan_send"))
                    && !consumes_key
                    && let Operand::Copy(vp) = arg
                    && vp.projection.is_empty()
                    && (vp.local.0 as usize) < body.locals.len()
                    && tcx
                        .rc_meta(&format!(
                            "gos_rc_meta_boxaggr_{}",
                            body.locals[vp.local.0 as usize].ty.as_u32()
                        ))
                        .is_some()
                {
                    continue;
                }
                if let Operand::Copy(p) = arg
                    && p.projection.is_empty()
                    && (p.local.0 as usize) < body.locals.len()
                {
                    for (path, kind) in
                        aggregate_rc_field_paths(tcx, body.locals[p.local.0 as usize].ty)
                    {
                        terminator_field_retains.push((block_idx, p.local, path, kind));
                    }
                }
            }
        }
    }

    // A local is *owned* (holds a reference this function must release)
    // only when an assignment gives it ownership:
    // - `gos_rc_alloc` (fresh allocation),
    // - a user-function call that returns an RC value (the callee minted
    //   the caller's reference via its return-copy retain),
    // - `to = Copy(from)` of an RC value (retained above).
    // Values *loaded* from a structure (`gos_load`, match-arm bindings,
    // field/index reads) or returned by a runtime accessor are interior
    // borrows - the containing object still owns them, so releasing them
    // here would double-free. They are excluded.
    // Locals that are the source of a bare `x = Copy(y)` statement: the copy
    // *target* becomes the owner. Used below to decide whether a by-value enum
    // payload extraction is owned by this frame (used inline) or by a binding
    // it was copied into (`let x = to_json()?`).
    let BareCopies {
        sourced: copy_sourced,
        sourced_to_binding: copy_sourced_to_binding,
        target: copy_target,
        extracted_twice,
    } = bare_copies(body);
    // A payload taken out of a carrier the frame empties right after
    // (`if let Some(v) = s` at `s`'s last read) has no other owner. A copy of
    // it into a reference (the receiver of `v.get()`) only borrows it, so the
    // extraction itself owns it then. Any other copy hands it to a binding.
    let copy_sourced_to_binding: Vec<bool> = {
        let mut moved_out = vec![false; n_locals];
        for block in &body.blocks {
            for (si, stmt) in block.stmts.iter().enumerate() {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, args },
                } = &stmt.kind
                    && *name == "gos_rt_result_payload"
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                    && let Some(Operand::Copy(c)) = args.first()
                    && c.projection.is_empty()
                    && emptied_right_after(&block.stmts, si, c.local)
                {
                    moved_out[place.local.0 as usize] = true;
                }
            }
        }
        let mut owners = copy_sourced_to_binding.clone();
        for (i, owner) in owners.iter_mut().enumerate() {
            if !*owner || !moved_out[i] {
                continue;
            }
            let copied_to_owner = body.blocks.iter().flat_map(|b| &b.stmts).any(|stmt| {
                matches!(&stmt.kind, StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Copy(p)) }
                    if p.projection.is_empty()
                        && p.local.0 as usize == i
                        && place.local != Local::RETURN
                        && !matches!(
                            body.locals.get(place.local.0 as usize).map(|l| tcx.kind_of(l.ty)),
                            Some(gossamer_types::TyKind::Ref { .. })
                        ))
            });
            *owner = copied_to_owner;
        }
        owners
    };
    // Payload locals read out of a carrier this frame consumed by value, and
    // how many bindings copy each one. `let v = f()?` lowers to an extraction
    // followed by a copy, so the binding - not the extraction - is the owner;
    // a payload copied more than once has no single owner and is left alone.
    let mut payload_src = vec![false; n_locals];
    let mut payload_copies = vec![0usize; n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, args },
                } if *name == "gos_rt_result_payload"
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                    && !enum_arg_is_borrowed(args)
                    && carrier_is_frame_owned(args)
                    // A carrier that is a copy of another (a named binding of
                    // a call's answer) keeps its payload and releases it
                    // itself, so a copy of the payload owns nothing.
                    && !matches!(args.first(), Some(Operand::Copy(c))
                        if (c.local.0 as usize) < n_locals
                            && (extracted_twice[c.local.0 as usize]
                                || copy_target[c.local.0 as usize])) =>
                {
                    payload_src[place.local.0 as usize] = true;
                }
                StatementKind::Assign {
                    rvalue: Rvalue::Use(Operand::Copy(p)),
                    ..
                } if p.projection.is_empty() && (p.local.0 as usize) < n_locals => {
                    payload_copies[p.local.0 as usize] += 1;
                }
                _ => {}
            }
        }
    }

    // A reference-counted payload extracted out of a BORROWED container slot
    // (see `borrowed_enum_src`) into a binding this frame will own and
    // release (the `owned` `gos_rt_result_payload` arm below) needs its
    // own share: retain at the extraction site so the binding's release
    // and the container's element deep-free are both balanced. The
    // gating mirrors that `owned` arm exactly - retain iff a release
    // will be scheduled.
    for (block_idx, block) in body.blocks.iter().enumerate() {
        for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::CallIntrinsic { name, args },
            } = &stmt.kind
                && *name == "gos_rt_result_payload"
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && !copy_sourced[place.local.0 as usize]
                && tcx.is_rc_managed(body.locals[place.local.0 as usize].ty)
                && enum_arg_is_borrowed(args)
                && match args.first() {
                    Some(Operand::Copy(p)) if p.projection.is_empty() => {
                        let e = p.local.0 as usize;
                        e >= n_locals
                            || (!copy_sourced[e] && !copy_target[e] && !extracted_twice[e])
                    }
                    _ => true,
                }
            {
                retain_sites.push((block_idx, stmt_idx, place.local, 1));
            }
        }
    }

    // Destinations of runtime calls answering a counted aggregate blob, which
    // the holder walk owns whatever their arm types say.
    let mut counted_answer_dest = vec![false; n_locals];
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
            && answers_counted_blob(name, destination.local, body, tcx)
        {
            counted_answer_dest[destination.local.0 as usize] = true;
        }
    }
    // Kept apart from `retain_sites` until move elision has run: moving the
    // payload on (`kept.push(s)`) passes this reference, and the holder still
    // frees its own.
    let mut holder_payload_retains: Vec<(usize, usize, Local, usize)> = Vec::new();
    // `match view(b) { Ok(s) => s, Err(e) => e.body }` on a `Result` holder
    // whose other arm is a struct: the holder frees its `String` (or other
    // counted) payload when it is freed, so reading the payload out adds a
    // reference, whether it is used in place or copied to a binding.
    for (block_idx, block) in body.blocks.iter().enumerate() {
        for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::CallIntrinsic { name, args },
            } = &stmt.kind
                && *name == "gos_rt_result_payload"
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && (tcx.is_rc_managed(body.locals[place.local.0 as usize].ty)
                    || matches!(
                        tcx.kind_of(body.locals[place.local.0 as usize].ty),
                        gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
                    ))
                && carrier_is_frame_owned(args)
                && let Some(Operand::Copy(src)) = args.first()
                && src.projection.is_empty()
                && (src.local.0 as usize) < n_locals
                && !copy_sourced[src.local.0 as usize]
                && !copy_target[src.local.0 as usize]
                // Payloads of these carriers are already retained when read.
                && !borrowed_enum_src[src.local.0 as usize]
                && holder_counted_arm_kinds(tcx, body.locals[src.local.0 as usize].ty).is_some()
                && (holds_counted_blob_arm(tcx, body.locals[src.local.0 as usize].ty)
                    || counted_answer_dest[src.local.0 as usize])
            {
                holder_payload_retains.push((block_idx, stmt_idx, place.local, 1));
            }
        }
    }

    let mut owned = vec![false; n_locals];
    // Vec / Slice locals that became owned by extracting a `Vec`/`[T]` field
    // out of a by-value aggregate (`let v = rec.data`, or the borrowed method
    // receiver temp of `rec.data.len()`). Unlike a `String` field extract -
    // whose local is `is_rc_managed` and so lands in `releasable` for a
    // `gos_rt_rc_release` - a Vec local is not RC-managed, so it is released
    // here explicitly through `gos_rt_vec_free`, balancing the `gos_rt_vec_retain`
    // the field pass mints at the extract. The container-drop pass never marks
    // these (they are neither constructor nor call destinations), so there is
    // no double free.
    let mut vec_field_extract = vec![false; n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
            {
                let i = place.local.0 as usize;
                if i >= n_locals {
                    continue;
                }
                if body.locals[i].region {
                    // Region-owned: freed wholesale at pop, never released here.
                    continue;
                }
                match rvalue {
                    Rvalue::CallIntrinsic { name, .. }
                        if *name == "gos_rc_alloc" || *name == "gos_rc_alloc_tagged" =>
                    {
                        owned[i] = true;
                    }
                    // The RC cell a `Weak` observes for a by-value aggregate
                    // referent: the frame that created it owns its strong
                    // reference and releases it at scope end, after which the
                    // outstanding weak count decides when the cell is freed.
                    Rvalue::CallIntrinsic { name, .. } if *name == "gos_rt_rc_weak_cell" => {
                        owned[i] = true;
                    }
                    // The shadow local pinning a `w.upgrade()` result: the
                    // upgrade shim took a fresh strong reference for the
                    // `Some` payload, and this extract (null for `None`)
                    // is the frame's owning handle on it - released at
                    // scope exit / reassignment like any owned RC local.
                    Rvalue::CallIntrinsic { name, .. } if *name == "gos_rt_weak_opt_payload" => {
                        owned[i] = true;
                    }
                    // A `String` payload moved out of a consumed by-value
                    // `Result`/`Option`/inline enum (`match o { Some(s) => … }`)
                    // and used INLINE (not copied into an owning binding). The
                    // frame owns it and must release it; the enum value itself
                    // frees nothing. When the extraction is copied into a
                    // binding (`let x = to_json()?`), that binding owns it (the
                    // `Use(Copy)` arm below) - so this arm excludes
                    // `copy_sourced` to avoid double-freeing the autoderive path.
                    // A `String` payload moved out of a consumed by-value
                    // `Result`/`Option`/inline enum (`match o { Some(s) => … }`)
                    // and used INLINE (not copied into an owning binding). The
                    // frame owns it and must release it; the enum value itself
                    // frees nothing. When the extraction is copied into a
                    // binding (`let x = to_json()?`), that binding owns it (the
                    // `Use(Copy)` arm below) - so this arm excludes
                    // `copy_sourced` to avoid double-freeing the autoderive path.
                    // `let v = f()?` / `let v = match r { Ok(v) => v, .. }` with a
                    // `Vec` payload: the extraction is copied into this binding,
                    // which becomes the payload's only owner. A GosVec carries no
                    // RC header, so it is released through the vec path.
                    Rvalue::Use(Operand::Copy(p))
                        if p.projection.is_empty()
                            && (p.local.0 as usize) < n_locals
                            && payload_src[p.local.0 as usize]
                            && payload_copies[p.local.0 as usize] == 1
                            && !copy_target[p.local.0 as usize]
                            && matches!(
                                tcx.kind_of(body.locals[i].ty),
                                gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
                            ) =>
                    {
                        owned[i] = true;
                        vec_field_extract[i] = true;
                    }
                    // A `Vec` / `[T]` payload moved out of a consumed by-value
                    // `Result`/`Option`/inline enum (`match r { Ok(v) => … }`,
                    // `if let`, `?`). The carrier frees nothing, and a GosVec
                    // carries no RC header, so this local is the only owner and
                    // is released through the same `gos_rt_vec_free` path an
                    // aggregate-field extract uses. A parameter's carrier is
                    // lent by the caller, which keeps the payload's share.
                    Rvalue::CallIntrinsic { name, args }
                        if *name == "gos_rt_result_payload"
                            && carrier_is_frame_owned(args)
                            && !copy_sourced[i]
                            && matches!(
                                tcx.kind_of(body.locals[i].ty),
                                gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
                            )
                            && !enum_arg_is_borrowed(args)
                            && match args.first() {
                                Some(Operand::Copy(p)) if p.projection.is_empty() => {
                                    let e = p.local.0 as usize;
                                    e >= n_locals
                                        || (!copy_sourced[e]
                                            && !copy_target[e]
                                            && !extracted_twice[e])
                                }
                                _ => true,
                            } =>
                    {
                        owned[i] = true;
                        vec_field_extract[i] = true;
                    }
                    // Any other reference-counted payload read out of a
                    // consumed by-value carrier and used where it stands - a
                    // `String`, a payload-bearing enum node whose arm is
                    // matched inline. The carrier releases nothing, so the
                    // frame holds the payload's one share and gives it back at
                    // scope; the node's own meta then frees the heap fields it
                    // carries.
                    Rvalue::CallIntrinsic { name, args }
                        if *name == "gos_rt_result_payload"
                            && !copy_sourced_to_binding[i]
                            && tcx.is_rc_managed(body.locals[i].ty)
                            && carrier_is_frame_owned(args)
                            && match args.first() {
                                Some(Operand::Copy(p)) if p.projection.is_empty() => {
                                    let e = p.local.0 as usize;
                                    e >= n_locals
                                        || (!copy_sourced[e]
                                            && !copy_target[e]
                                            && !extracted_twice[e])
                                }
                                _ => true,
                            } =>
                    {
                        owned[i] = true;
                    }
                    Rvalue::Use(Operand::Copy(p))
                        if p.projection.is_empty()
                            && (p.local.0 as usize) < n_locals
                            && tcx.is_rc_managed(body.locals[p.local.0 as usize].ty) =>
                    {
                        owned[i] = true;
                    }
                    // A String binding copied from an untyped borrowed
                    // word-slot element: the retain arm above minted its
                    // share, so the frame owns and releases it like any
                    // RC copy (the source local is typed i64, so the
                    // rc-managed arm above cannot see it).
                    Rvalue::Use(Operand::Copy(p))
                        if p.projection.is_empty()
                            && (p.local.0 as usize) < n_locals
                            && borrowed_word_elem_src[p.local.0 as usize]
                            && matches!(
                                tcx.kind_of(body.locals[i].ty),
                                gossamer_types::TyKind::String
                            ) =>
                    {
                        owned[i] = true;
                    }
                    // Identity tag of an RC enum pointer: same ownership
                    // shape as `Copy`.
                    Rvalue::CallIntrinsic { name, args }
                        if *name == "gos_enum_tag"
                            && matches!(
                                args.first(),
                                Some(Operand::Copy(p))
                                    if p.projection.is_empty()
                                        && (p.local.0 as usize) < n_locals
                                        && tcx.is_rc_managed(
                                            body.locals[p.local.0 as usize].ty
                                        )
                            ) =>
                    {
                        owned[i] = true;
                    }
                    // `s = Copy(payload)` where the `?` / match extraction left
                    // the source local typed `Var` but the binding settled on a
                    // concrete RC type (`let s = f()?` for `f -> Result<String,
                    // _>`): the consumed enum transferred the payload's
                    // ownership to this binding, so the frame must release it.
                    // Field-extract `X = Copy(Y.field)` of an RC field: X owns a
                    // new reference to that value (retained at the extract site
                    // in the field pass), released at scope like any RC local.
                    //
                    // `Y` reaches the aggregate either by value or through a
                    // `&`/`&mut` parameter, and the extract mints the same
                    // share either way, so ownership is read through the
                    // pointee - the identical predicate the retain pass uses.
                    // A value-container field is excluded there and so is
                    // excluded here: no share is minted for one, so none is
                    // owed back.
                    // A peek (`h.shards.links[0]`) reads the field in place
                    // and owns nothing.
                    Rvalue::Use(Operand::Copy(p))
                        if (p.local.0 as usize) < n_locals
                            && !lent[i]
                            && field_extract_mints_share(tcx, body, p) =>
                    {
                        owned[i] = true;
                        // An iterator handle is counted outside the RC
                        // header the same way a sequence is.
                        if matches!(
                            tcx.kind_of(body.locals[i].ty),
                            gossamer_types::TyKind::Vec(_)
                                | gossamer_types::TyKind::Slice(_)
                                | gossamer_types::TyKind::Iterator(_)
                        ) {
                            vec_field_extract[i] = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
        {
            let i = destination.local.0 as usize;
            // A user function transfers ownership of its RC return value;
            // a runtime accessor (`gos_rt_*`) or a raw `gos_load` /
            // `gos_store` may hand back an interior borrow it still owns,
            // so do not treat that as owned. `gos_load` appears in
            // terminator position (not just as a `CallIntrinsic`
            // statement) when it sits at a block boundary - e.g. the
            // element load of a `for x in xs` loop body. Releasing such a
            // borrow frees a value the container still owns (double-free /
            // use-after-free on the next iteration).
            // `gos_rt_rc_downgrade` is the one runtime call that hands
            // back an *owned* reference (a fresh weak count) rather than
            // an interior borrow: the local owns that weak count and must
            // weak_release it at scope end. Every other `gos_rt_*` return
            // is a borrow the runtime still owns.
            // An `unwrap` hands over the payload's share only when the frame
            // owns the carrier; on a carrier that views a container's element
            // (`xs.first()`, `xs.max_by_key(f)`) the payload stays the
            // container's, and a binding copied from it takes its own share.
            let owns_return = match callee {
                Operand::FnRef { .. } => true,
                Operand::Const(ConstValue::Str(name)) => {
                    (!name.starts_with("gos_rt_") && name != "gos_load" && name != "gos_store")
                        || name == "gos_rt_rc_downgrade"
                        || (mints_owned_string(name)
                            && !(matches!(
                                name.as_str(),
                                "gos_rt_option_unwrap" | "gos_rt_result_unwrap"
                            ) && enum_arg_is_borrowed(args)))
                        || mints_owned_error(name)
                        || gossamer_abi::mints_owned_node(name)
                }
                _ => true,
            };
            // Region-owned call results (e.g. a tree built inside a region
            // block) are freed at pop - never release them here.
            if owns_return && i < n_locals && !body.locals[i].region {
                owned[i] = true;
            }
        }
    }

    // Move elision. An owned local that is *read exactly once*, and whose
    // single read is a consuming acquisition (copy / store / aggregate /
    // container-push), transfers its single reference to the new owner:
    // no retain at that site and no release of the source. This collapses
    // the common construct-and-move pattern (build a child, store it into
    // a node, return the node) to zero refcount traffic, while genuine
    // aliasing (`let b = a; let c = a`, two reads) still retains.
    //
    // `total_reads` must never *under*-count, or a still-aliased value
    // would be elided and double-freed; counting every operand and
    // place-base appearance (writes excepted) keeps it conservative.
    let mut total_reads = vec![0u32; n_locals];
    let bump = |reads: &mut [u32], op: &Operand| {
        // Only a bare (unprojected) Copy aliases the value itself; a
        // projected copy reads a field, which is a separate value.
        if let Operand::Copy(p) = op
            && p.projection.is_empty()
        {
            let i = p.local.0 as usize;
            if i < n_locals {
                reads[i] = reads[i].saturating_add(1);
            }
        }
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { rvalue, .. } = &stmt.kind {
                match rvalue {
                    Rvalue::Use(op)
                    | Rvalue::UnaryOp { operand: op, .. }
                    | Rvalue::Cast { operand: op, .. }
                    | Rvalue::Repeat { value: op, .. } => bump(&mut total_reads, op),
                    Rvalue::BinaryOp { lhs, rhs, .. } => {
                        bump(&mut total_reads, lhs);
                        bump(&mut total_reads, rhs);
                    }
                    Rvalue::Aggregate { operands, .. } => {
                        for op in operands {
                            bump(&mut total_reads, op);
                        }
                    }
                    Rvalue::CallIntrinsic { name, args } => {
                        if *name == "gos_store" {
                            // Only the stored value (arg 2) flows; the
                            // object (arg 0) is merely written through.
                            if let Some(op) = args.get(2) {
                                bump(&mut total_reads, op);
                            }
                        } else if *name == "gos_enum_set_disc" {
                            // Writes the discriminant byte through the
                            // pointer; aliases nothing.
                        } else if *name != "gos_load" && *name != "gos_enum_disc" {
                            // `gos_load` / `gos_enum_disc` only access
                            // their object; every other intrinsic
                            // consumes its args.
                            for op in args {
                                bump(&mut total_reads, op);
                            }
                        }
                    }
                    // `Ref`/`Len`/projected reads access memory, they do
                    // not alias the bare value.
                    Rvalue::Ref { .. } | Rvalue::Len(_) => {}
                    // Reads a scalar global by symbol; aliases no local.
                    Rvalue::StaticLoad(_) => {}
                }
            }
        }
        match &block.terminator {
            Terminator::SwitchInt { discriminant, .. } => bump(&mut total_reads, discriminant),
            Terminator::Call { callee, args, .. } => {
                bump(&mut total_reads, callee);
                for op in args {
                    bump(&mut total_reads, op);
                }
            }
            Terminator::Assert { cond, msg, .. } => {
                bump(&mut total_reads, cond);
                for op in msg.operands() {
                    bump(&mut total_reads, op);
                }
            }
            _ => {}
        }
    }
    // `let xs = f()` binds the callee's value to a name: the call result is
    // read exactly once, by this copy, so its share transfers to the binding
    // and the binding is what owes the release. Without this the binding is
    // not an owner, so the share it took from the temporary is never given
    // back - a leak that only shows once the value is stored somewhere that
    // counts shares.
    //
    // A local defined at more than one place (the value an `if` or `match`
    // answers, filled by each arm) takes its value from several sources, and
    // only the one this copy reads hands its share over, so the transfer
    // applies to a local with a single defining copy.
    {
        let mut definitions = vec![0usize; n_locals];
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign { place, rvalue } = &stmt.kind
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                    && !matches!(rvalue, Rvalue::Use(Operand::Const(_)))
                {
                    definitions[place.local.0 as usize] += 1;
                }
            }
            if let Terminator::Call { destination, .. } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_locals
            {
                definitions[destination.local.0 as usize] += 1;
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for block in &body.blocks {
                for stmt in &block.stmts {
                    if let StatementKind::Assign { place, rvalue } = &stmt.kind
                        && place.projection.is_empty()
                        && (place.local.0 as usize) < n_locals
                        && !owned[place.local.0 as usize]
                        && definitions[place.local.0 as usize] == 1
                        && let Rvalue::Use(Operand::Copy(src)) = rvalue
                        && src.projection.is_empty()
                        && (src.local.0 as usize) < n_locals
                        && owned[src.local.0 as usize]
                        && total_reads[src.local.0 as usize] == 1
                        && !body.locals[place.local.0 as usize].region
                    {
                        owned[place.local.0 as usize] = true;
                        // A `Vec` owner's release goes with its share: the
                        // binding gives it back, the source no longer does.
                        if vec_field_extract[src.local.0 as usize] {
                            vec_field_extract[src.local.0 as usize] = false;
                            vec_field_extract[place.local.0 as usize] = true;
                        }
                        changed = true;
                    }
                }
            }
        }
    }

    // `let x = match o { Some(c) => c  None => make()? }`: `x` owns the
    // `Some` payload, but on the `None` path it copies a binding that is
    // freed on its own. That copy adds a reference so both can be freed,
    // unless another rule already gives the copy its reference.
    let mut join_retains: Vec<(usize, usize, Local)> = Vec::new();
    let mut definitions = vec![0usize; n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && !matches!(rvalue, Rvalue::Use(Operand::Const(_)))
            {
                definitions[place.local.0 as usize] += 1;
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
        {
            definitions[destination.local.0 as usize] += 1;
        }
    }
    for (block_idx, block) in body.blocks.iter().enumerate() {
        for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(op),
            } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && place.local != Local::RETURN
                && owned[place.local.0 as usize]
                && definitions[place.local.0 as usize] > 1
                && let Some(l) = vec_operand(op)
                && l != place.local
                && owned[l.0 as usize]
            {
                join_retains.push((block_idx, stmt_idx, l));
            }
        }
    }

    // A whole copy into a lent slot (a method receiver read in place) takes
    // no share: the slot releases nothing, so the copy is neither a retain
    // nor a move of its source.
    retain_sites.retain(|&(bi, si, l, _)| {
        !matches!(
            body.blocks.get(bi).and_then(|b| b.stmts.get(si)).map(|stmt| &stmt.kind),
            Some(StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            }) if place.projection.is_empty()
                && src.local == l
                && src.projection.is_empty()
                && lent.get(place.local.0 as usize).copied().unwrap_or(false)
        )
    });
    // A local has a consuming read iff it sources a retain site.
    let mut consuming_read = vec![false; n_locals];
    for (_, _, l, _) in &retain_sites {
        let i = l.0 as usize;
        if i < n_locals {
            consuming_read[i] = true;
        }
    }
    for (_, l) in &terminator_retains {
        let i = l.0 as usize;
        if i < n_locals {
            consuming_read[i] = true;
        }
    }
    for &(_, _, l) in &extraction_moves {
        let i = l.0 as usize;
        if i < n_locals {
            consuming_read[i] = true;
        }
    }
    // A source read inside a loop runs on every iteration, so a static read
    // count of 1 does not license a move: the value is re-read across the loop
    // back-edge. Move-eliding the retain there while the destination is
    // released each iteration over-releases the source (refcount underflow ->
    // premature free). Compute the blocks on a cycle, then forbid move-elision
    // for any local read inside one - keeping the balancing retain.
    let nb = body.blocks.len();
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| match &b.terminator {
            Terminator::Goto { target } => vec![target.0 as usize],
            Terminator::SwitchInt { arms, default, .. } => {
                let mut v: Vec<usize> = arms.iter().map(|(_, t)| t.0 as usize).collect();
                v.push(default.0 as usize);
                v
            }
            Terminator::Call { target, .. } => target.iter().map(|t| t.0 as usize).collect(),
            Terminator::Assert { target, .. } => vec![target.0 as usize],
            Terminator::Drop { target, .. } => vec![target.0 as usize],
            _ => Vec::new(),
        })
        .collect();
    let block_in_loop: Vec<bool> = (0..nb)
        .map(|start| {
            // `start` lies on a cycle iff it is reachable from one of its own
            // successors (a path leaves `start` and returns to it).
            let mut seen = vec![false; nb];
            let mut stack: Vec<usize> = succs[start].clone();
            while let Some(b) = stack.pop() {
                if b == start {
                    return true;
                }
                if b >= nb || seen[b] {
                    continue;
                }
                seen[b] = true;
                stack.extend(succs[b].iter().copied());
            }
            false
        })
        .collect();
    let mut read_in_loop = vec![false; n_locals];
    // Locals (re)assigned inside a loop hold a fresh value each iteration, so
    // a single read of them is a genuine move (the value is consumed and
    // replaced, e.g. an accumulator or a per-iteration binding moved into a
    // container). Only a loop-INVARIANT source - read in the loop but defined
    // outside it - is re-read across the back-edge and must keep its retain.
    let mut assigned_in_loop = vec![false; n_locals];
    let mark_copy = |op: &Operand, out: &mut Vec<bool>| {
        if let Operand::Copy(p) = op
            && p.projection.is_empty()
            && (p.local.0 as usize) < n_locals
        {
            out[p.local.0 as usize] = true;
        }
    };
    for (bi, block) in body.blocks.iter().enumerate() {
        if !block_in_loop[bi] {
            continue;
        }
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, .. } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
            {
                assigned_in_loop[place.local.0 as usize] = true;
            }
            if let StatementKind::Assign { rvalue, .. } = &stmt.kind {
                match rvalue {
                    Rvalue::Use(op)
                    | Rvalue::UnaryOp { operand: op, .. }
                    | Rvalue::Cast { operand: op, .. }
                    | Rvalue::Repeat { value: op, .. } => mark_copy(op, &mut read_in_loop),
                    Rvalue::BinaryOp { lhs, rhs, .. } => {
                        mark_copy(lhs, &mut read_in_loop);
                        mark_copy(rhs, &mut read_in_loop);
                    }
                    Rvalue::Aggregate { operands, .. } => {
                        for op in operands {
                            mark_copy(op, &mut read_in_loop);
                        }
                    }
                    Rvalue::CallIntrinsic { args, .. } => {
                        for op in args {
                            mark_copy(op, &mut read_in_loop);
                        }
                    }
                    _ => {}
                }
            }
        }
        match &block.terminator {
            Terminator::SwitchInt { discriminant, .. } => {
                mark_copy(discriminant, &mut read_in_loop);
            }
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                mark_copy(callee, &mut read_in_loop);
                for op in args {
                    mark_copy(op, &mut read_in_loop);
                }
                if destination.projection.is_empty() && (destination.local.0 as usize) < n_locals {
                    assigned_in_loop[destination.local.0 as usize] = true;
                }
            }
            Terminator::Assert { cond, msg, .. } => {
                mark_copy(cond, &mut read_in_loop);
                for op in msg.operands() {
                    mark_copy(op, &mut read_in_loop);
                }
            }
            _ => {}
        }
    }
    // A loop-invariant source (read inside a loop, not reassigned there) is
    // re-read every iteration, so its single static read is not a move.
    let mut moved: Vec<bool> = (0..n_locals)
        .map(|i| {
            owned[i]
                // A view has no share of its own to hand over.
                && !enum_child_borrow[i]
                && total_reads[i] == 1
                && consuming_read[i]
                && !(read_in_loop[i] && !assigned_in_loop[i])
        })
        .collect();

    // A move elision is only sound when the consuming read runs on EVERY
    // path from the value's assignment to function exit: with the retain
    // and the owner release both elided, a path that skips the consume
    // (`if cond { keys.push(v) }`) never frees the value. Keep the
    // elision only when the consuming site's block lies on every
    // assignment-to-return path - checked by walking the CFG from each
    // assignment with the consuming block removed; reaching a Return
    // means a consume-skipping path exists, so the retain/release pair
    // must stay (the balanced counts are correct on both paths).
    {
        // The single consuming site's block per local (total_reads == 1
        // guarantees at most one). A statement-position consume mid-block
        // still runs whenever its block is entered, so block granularity
        // is exact for the walk below; the same-block case additionally
        // requires the consume at or after the assignment position.
        let mut consume_site: Vec<Option<(usize, usize)>> = vec![None; n_locals];
        for (bi, si, l, _) in &retain_sites {
            let i = l.0 as usize;
            if i < n_locals {
                consume_site[i] = Some((*bi, *si));
            }
        }
        for (bi, l) in &terminator_retains {
            let i = l.0 as usize;
            if i < n_locals {
                consume_site[i] = Some((*bi, usize::MAX));
            }
        }
        for &(bi, si, l) in &extraction_moves {
            let i = l.0 as usize;
            if i < n_locals {
                consume_site[i] = Some((bi, si));
            }
        }
        let mut assign_sites: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_locals];
        for (bi, block) in body.blocks.iter().enumerate() {
            for (si, stmt) in block.stmts.iter().enumerate() {
                if let StatementKind::Assign { place, rvalue } = &stmt.kind
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                    // Null initialization carries no allocation to transfer.
                    // Counting it as an earlier value blocks moves of guarded
                    // conditional owners and retains loop results into fields
                    // while only the final result receives scope cleanup.
                    && !matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0))))
                {
                    assign_sites[place.local.0 as usize].push((bi, si));
                }
            }
            if let Terminator::Call { destination, .. } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_locals
            {
                assign_sites[destination.local.0 as usize].push((bi, usize::MAX));
            }
        }
        let successors = |bi: usize| -> Vec<usize> {
            match &body.blocks[bi].terminator {
                Terminator::Goto { target } => vec![target.0 as usize],
                Terminator::SwitchInt { arms, default, .. } => {
                    let mut v: Vec<usize> = arms.iter().map(|(_, t)| t.0 as usize).collect();
                    v.push(default.0 as usize);
                    v
                }
                Terminator::Call { target, .. } => {
                    target.map(|t| vec![t.0 as usize]).unwrap_or_default()
                }
                Terminator::Assert { target, .. } => vec![target.0 as usize],
                _ => Vec::new(),
            }
        };
        // Whether a path from `start` that avoids the block `avoid` reaches a
        // Return or comes back to `again`, the assignment's block, which would
        // overwrite the value before it was consumed.
        let skips_consume = |start: usize, avoid: usize, again: usize| -> bool {
            let mut seen = vec![false; body.blocks.len()];
            let mut stack = vec![start];
            while let Some(b) = stack.pop() {
                if b == avoid || b >= body.blocks.len() || seen[b] {
                    continue;
                }
                if b == again {
                    return true;
                }
                seen[b] = true;
                if matches!(body.blocks[b].terminator, Terminator::Return) {
                    return true;
                }
                stack.extend(successors(b));
            }
            false
        };
        for i in 0..n_locals {
            if !moved[i] {
                continue;
            }
            // A final consuming read transfers only the last value. Earlier
            // definitions still need their release before being overwritten.
            // Keep a normal counted owner when several definitions can feed
            // the move, or a loop repeatedly defines it before a later read.
            if assign_sites[i].len() > 1 || (assigned_in_loop[i] && !read_in_loop[i]) {
                moved[i] = false;
                continue;
            }
            let Some((cbi, csi)) = consume_site[i] else {
                continue;
            };
            let covered = assign_sites[i].iter().all(|&(abi, asi)| {
                if abi == cbi {
                    // Same block: the consume covers this assignment only
                    // when it runs after it on the block's straight line.
                    return csi == usize::MAX || asi < csi;
                }
                // The assignment's block flows on through its successors;
                // if a Return, or the assignment again, is reachable without
                // entering the consuming block, a consume-skipping path exists.
                !successors(abi)
                    .into_iter()
                    .any(|s| skips_consume(s, cbi, abi))
            });
            if !covered {
                moved[i] = false;
            }
        }
    }

    // A rebound `Vec` owner gives back what it holds at every rebinding and
    // return, so no copy out of it is a move; settled before any retain is
    // cancelled on the premise that its source moved.
    let rebound = rebound_vec_owners(body, tcx);
    for (i, &is_rebound) in rebound.iter().enumerate() {
        if is_rebound {
            moved[i] = false;
        }
    }

    // An extraction without a scheduled release transfers the carrier's
    // reference into its binding. Storing that binding later does not give
    // the extraction another share to retain. The same applies when move
    // elision transfers the binding itself into an aggregate.
    {
        let cancelled: std::collections::HashSet<(usize, usize, u32)> = stored_extraction_retains
            .iter()
            .filter(|(_, _, payload, binding)| {
                !owned[payload.0 as usize] || moved[binding.0 as usize]
            })
            .map(|(bi, si, payload, _)| (*bi, *si, payload.0))
            .collect();
        if !cancelled.is_empty() {
            retain_sites.retain(|(bi, si, l, _)| !cancelled.contains(&(*bi, *si, l.0)));
        }
    }
    // A copy out of an extraction result took no retain on the premise that it
    // moves the value. Where move elision keeps the source as an owner, the
    // copy takes the share it would otherwise have taken, so the source's
    // release and the copy's give back one share each.
    for &(bi, si, l) in &extraction_moves {
        let i = l.0 as usize;
        if i < n_locals && owned[i] && !moved[i] {
            retain_sites.push((bi, si, l, 1));
        }
    }
    // Drop retains whose source is moved (the single reference transfers
    // to the new owner; no `+1`).
    retain_sites.retain(|(_, _, l, _)| !moved[l.0 as usize]);
    terminator_retains.retain(|(_, l)| !moved[l.0 as usize]);
    retain_sites.extend(holder_payload_retains);
    // Drop retains of immortal-by-construction constants.
    retain_sites.retain(|(_, _, l, _)| !const_init_only[l.0 as usize]);
    terminator_retains.retain(|(_, l)| !const_init_only[l.0 as usize]);
    // A binding whose type holds a cleanup lives to the end of its block and
    // keeps its share of the payload (see `own_carrier_payloads`), so the
    // payload read out of it takes a share of its own when the frame gives it
    // back, or a binding copied from it does. A reference copied from it
    // (`e.rows` reads through one) gives nothing back, so it takes no share.
    let scope_bound_bindings = scope_bound_binding_flags(body);
    let mut copied_to_owner = vec![false; n_locals];
    let mut payload_owners: Vec<usize> = Vec::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && src.projection.is_empty()
                && (src.local.0 as usize) < n_locals
                && owned.get(place.local.0 as usize).copied().unwrap_or(false)
                && is_rc(place.local.0 as usize)
            {
                copied_to_owner[src.local.0 as usize] = true;
            }
        }
    }
    for (block_idx, block) in body.blocks.iter().enumerate() {
        for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::CallIntrinsic { name, args },
            } = &stmt.kind
                && *name == "gos_rt_result_payload"
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && (owned[place.local.0 as usize] || copied_to_owner[place.local.0 as usize])
                && let Some(Operand::Copy(src)) = args.first()
                && src.projection.is_empty()
                && scope_bound_bindings
                    .get(src.local.0 as usize)
                    .copied()
                    .unwrap_or(false)
            {
                retain_sites.push((block_idx, stmt_idx, place.local, 1));
                payload_owners.push(place.local.0 as usize);
            }
        }
    }
    // The payload holds the share it took, so it gives it back as an owner
    // does; a binding copied from it takes a share of its own.
    for local in payload_owners {
        owned[local] = true;
    }
    // A rebound `Vec` owner takes a share of each value copied into it and
    // gives back what it holds before every rebinding and at every return.
    // A copy that is the source's last whole-local read is a transfer
    // instead: the reads that stand beside the buffer (element stores,
    // len, gets) take no share of it, so when nothing else releases the
    // source's own reference - it is not an RC owner, not an extraction
    // result, not itself rebound, each of which gives the value back
    // somewhere - that reference, a constructor's or a callee's answer
    // which nothing else frees, moves into the owner whole, and the
    // owner's release-before-rebinding and death are what free it.
    // `copy_is_last_use` rejects a source read after the copy or across a
    // back-edge without redefinition, and the statement-copy count rejects
    // a sibling branch handing the same reference to a second owner.
    let mut stmt_copy_reads = vec![0u32; n_locals];
    {
        let bump = |op: &Operand, reads: &mut [u32]| {
            if let Operand::Copy(p) = op
                && p.projection.is_empty()
                && (p.local.0 as usize) < reads.len()
            {
                let i = p.local.0 as usize;
                reads[i] = reads[i].saturating_add(1);
            }
        };
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign { rvalue, .. } = &stmt.kind {
                    match rvalue {
                        Rvalue::Use(op)
                        | Rvalue::UnaryOp { operand: op, .. }
                        | Rvalue::Cast { operand: op, .. }
                        | Rvalue::Repeat { value: op, .. } => bump(op, &mut stmt_copy_reads),
                        Rvalue::BinaryOp { lhs, rhs, .. } => {
                            bump(lhs, &mut stmt_copy_reads);
                            bump(rhs, &mut stmt_copy_reads);
                        }
                        Rvalue::Aggregate { operands, .. } => {
                            for op in operands {
                                bump(op, &mut stmt_copy_reads);
                            }
                        }
                        Rvalue::CallIntrinsic { args, .. } => {
                            for op in args {
                                bump(op, &mut stmt_copy_reads);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    // Locals holding a word read straight out of a field the aggregate keeps
    // and minted no share for, so there is none to hand on.
    let mut field_view = vec![false; n_locals];
    for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
        if let StatementKind::Assign {
            place,
            rvalue: Rvalue::Use(Operand::Copy(src)),
        } = &stmt.kind
            && place.projection.is_empty()
            && (place.local.0 as usize) < n_locals
            && !src.projection.is_empty()
            && !owned[place.local.0 as usize]
        {
            field_view[place.local.0 as usize] = true;
        }
    }
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && src.projection.is_empty()
                && rebound[place.local.0 as usize]
                && !moved[src.local.0 as usize]
            {
                let s = src.local.0 as usize;
                let transfer = s > arity
                    && !body.locals[s].region
                    && stmt_copy_reads[s] == 1
                    && !vec_field_extract[s]
                    && !field_view[s]
                    && !rebound[s]
                    && !(is_rc(s) && owned[s])
                    && copy_is_last_use(body, (bi, si), src.local);
                if !transfer {
                    retain_sites.push((bi, si, src.local, 1));
                }
            }
        }
    }
    for (i, &is_rebound) in rebound.iter().enumerate() {
        if is_rebound {
            owned[i] = true;
            vec_field_extract[i] = true;
            moved[i] = false;
        }
    }

    // Releasable owners: RC locals (not parameter / return slot) that are
    // owned here and not moved out. Each surviving new reference was
    // retained above, so releasing every owner keeps the count balanced.
    // A local whose value flows into the return slot must NOT be released here
    // - the caller receives and owns it (else an owned producer result that is
    // returned would be freed at scope AND by the caller). Backward closure
    // from `Local::RETURN` over bare `Copy` and aggregate-operand edges.
    let mut flows_to_return = vec![false; n_locals];
    flows_to_return[Local::RETURN.0 as usize] = true;
    let mut rf_changed = true;
    while rf_changed {
        rf_changed = false;
        for block in &body.blocks {
            for stmt in &block.stmts {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                if !place.projection.is_empty() || (place.local.0 as usize) >= n_locals {
                    continue;
                }
                if !flows_to_return[place.local.0 as usize] {
                    continue;
                }
                let mut mark = |l: Local, ch: &mut bool| {
                    let f = l.0 as usize;
                    if f < n_locals && !flows_to_return[f] {
                        flows_to_return[f] = true;
                        *ch = true;
                    }
                };
                match rvalue {
                    Rvalue::Use(Operand::Copy(pp)) if pp.projection.is_empty() => {
                        mark(pp.local, &mut rf_changed);
                    }
                    // Identity tag: the source IS the returned allocation.
                    Rvalue::CallIntrinsic { name, args } if *name == "gos_enum_tag" => {
                        if let Some(Operand::Copy(pp)) = args.first()
                            && pp.projection.is_empty()
                        {
                            mark(pp.local, &mut rf_changed);
                        }
                    }
                    Rvalue::Aggregate { operands, .. } => {
                        for op in operands {
                            if let Operand::Copy(pp) = op
                                && pp.projection.is_empty()
                                // Aggregate construction acquires its own
                                // vector share. A transferred carrier payload
                                // still owns its original share and must free
                                // it even when the aggregate is returned.
                                && vec_operand(op).is_none()
                            {
                                mark(pp.local, &mut rf_changed);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    // A `Vec` the caller lent - a `Vec` parameter, or the payload of a
    // parameter carrier, directly or through copies - that flows into the
    // return slot leaves holding a share the caller will give back, so the
    // copy that carries it out of the lent locals mints one. A local is lent
    // when every definition it has is lent; a `return v` of a bare `Vec`
    // parameter keeps the rule above that already mints its share.
    {
        let is_vec = |i: usize| {
            matches!(
                tcx.kind_of(body.locals[i].ty),
                gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
            )
        };
        let is_param = |i: usize| (1..=arity).contains(&i);
        let mut lent: Vec<bool> = (0..n_locals).map(|i| is_vec(i) && i != 0).collect();
        let mut has_def = vec![false; n_locals];
        for block in &body.blocks {
            if let Terminator::Call { destination, .. } = &block.terminator
                && (destination.local.0 as usize) < n_locals
            {
                has_def[destination.local.0 as usize] = true;
                lent[destination.local.0 as usize] = false;
            }
            for stmt in &block.stmts {
                if let StatementKind::Assign { place, .. }
                | StatementKind::SetDiscriminant { place, .. } = &stmt.kind
                    && (place.local.0 as usize) < n_locals
                {
                    has_def[place.local.0 as usize] = true;
                }
            }
        }
        for (i, slot) in lent.iter_mut().enumerate() {
            if !is_param(i) && !has_def[i] {
                *slot = false;
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for block in &body.blocks {
                for stmt in &block.stmts {
                    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                        continue;
                    };
                    let d = place.local.0 as usize;
                    if d >= n_locals || !lent[d] || is_param(d) {
                        continue;
                    }
                    let keeps_lent = place.projection.is_empty()
                        && match rvalue {
                            Rvalue::Use(Operand::Copy(src)) => {
                                src.projection.is_empty()
                                    && (src.local.0 as usize) < n_locals
                                    && lent[src.local.0 as usize]
                            }
                            Rvalue::CallIntrinsic { name, args } => {
                                *name == "gos_enum_load"
                                    || (*name == "gos_rt_result_payload"
                                        && matches!(
                                            args.first(),
                                            Some(Operand::Copy(c))
                                                if c.projection.is_empty()
                                                    && is_param(c.local.0 as usize)
                                        ))
                            }
                            _ => false,
                        };
                    if !keeps_lent {
                        lent[d] = false;
                        changed = true;
                    }
                }
            }
        }
        for (block_idx, block) in body.blocks.iter().enumerate() {
            for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
                let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(src)),
                } = &stmt.kind
                else {
                    continue;
                };
                let (d, s) = (place.local.0 as usize, src.local.0 as usize);
                if place.projection.is_empty()
                    && src.projection.is_empty()
                    && d < n_locals
                    && s < n_locals
                    && flows_to_return[d]
                    && is_vec(s)
                    && lent[s]
                    && !lent[d]
                    // A rebound owner counted the value above.
                    && !rebound[d]
                    && !(d == Local::RETURN.0 as usize && is_param(s))
                    && !copyback_sites.contains(&(block_idx, stmt_idx))
                {
                    retain_sites.push((block_idx, stmt_idx, src.local, 1));
                }
            }
        }
        // The same holds when the lent `Vec` becomes the payload of a carrier
        // (`Ok(v)`, `Some(v)`): whoever ends up with the carrier releases the
        // payload, while the caller still releases its argument. A payload that
        // is a parameter, or read from a carrier the caller still uses, had a
        // reference added with the other carrier payloads above.
        for (block_idx, block) in body.blocks.iter().enumerate() {
            for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
                let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, args },
                } = &stmt.kind
                else {
                    continue;
                };
                if *name != "gos_rt_result_new"
                    || !place.projection.is_empty()
                    || (place.local.0 as usize) >= n_locals
                {
                    continue;
                }
                if let Some(Operand::Copy(src)) = args.get(1)
                    && src.projection.is_empty()
                    && (src.local.0 as usize) < n_locals
                    && is_vec(src.local.0 as usize)
                    && lent[src.local.0 as usize]
                    && !is_param(src.local.0 as usize)
                    && !retain_sites.iter().any(|&(block, stmt, local, _)| {
                        (block, stmt, local) == (block_idx, stmt_idx, src.local)
                    })
                {
                    retain_sites.push((block_idx, stmt_idx, src.local, 1));
                }
            }
        }
    }
    // A Vec/Slice local that was extracted from an aggregate field is an
    // owner too (the field pass retained its share), but is not `is_rc` (a
    // GosVec has no RC header). Release it through the same machinery so its
    // `gos_rt_vec_free` balances the extract-site `gos_rt_vec_retain`. Guarded
    // to body temporaries so a parameter / return-slot is never included.
    let is_vec_field_owner =
        |i: usize| vec_field_extract[i] && i > arity && i < n_locals && !body.locals[i].region;
    let releasable: Vec<Local> = (0..n_locals)
        .filter(|&i| {
            (is_rc(i) || is_vec_field_owner(i))
                && owned[i]
                && !moved[i]
                && !flows_to_return[i]
                // A view of a node the caller holds took no share, so it has
                // none to give back; see `enum_child_borrow`.
                && !enum_child_borrow[i]
        })
        .map(|i| Local(u32::try_from(i).unwrap_or(0)))
        .collect();

    // A `Vec` payload the frame releases is one the frame still holds when the
    // carrier takes it, so the carrier gets a share of its own here - the two
    // sides of the exchange the `vec_released` gate above books for a payload
    // an earlier pass already scheduled. Without it a released payload leaves
    // in the carrier with the frame's release freeing it under the caller.
    {
        let released: std::collections::HashSet<u32> = releasable.iter().map(|l| l.0).collect();
        for (block_idx, stmt_idx, local) in carrier_vec_sites.drain(..) {
            if released.contains(&local.0) {
                retain_sites.push((block_idx, stmt_idx, local, 1));
            }
        }
    }

    // Every call given an iterator frees it, except one that only advances it. An iterator
    // read out of a field is released by this frame too, so the call gets a new reference.
    for (block_idx, block) in body.blocks.iter().enumerate() {
        let Terminator::Call { callee, args, .. } = &block.terminator else {
            continue;
        };
        if matches!(callee, Operand::Const(ConstValue::Str(name))
            if name.starts_with("gos_rt_lazy_iter_next_"))
        {
            continue;
        }
        terminator_retains.extend(
            args.iter()
                .filter_map(&iter_operand)
                .filter(|local| releasable.contains(local))
                .map(|local| (block_idx, local)),
        );
    }

    // Return-copy move: `Local(0) = Copy(l)` in a `Return` block, where
    // `l` is a frame-owned RC local that flows into the return slot, is a
    // MOVE - `l`'s own reference transfers to the caller, and the frame
    // never releases `l` (it is `flows_to_return`, so excluded from
    // `releasable`). The return-copy retain scheduled above would mint a
    // SECOND reference nothing balances, leaking one per call whenever `l`
    // has other reads (the `s += ...; return s` accumulator: the `+=` and
    // the return copy) so plain single-read move-elision cannot fire. Drop
    // that retain. A parameter source keeps its retain - `is_rc` is false
    // for the borrowed params (`i <= arity`), so returning one genuinely
    // mints the caller's new reference and is left untouched.
    retain_sites.retain(|&(bi, si, l, _)| {
        let li = l.0 as usize;
        let is_return_copy = matches!(
            body.blocks.get(bi).and_then(|b| b.stmts.get(si)),
            Some(Statement {
                kind:
                    StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Use(Operand::Copy(src)),
                    },
                ..
            }) if place.local == Local::RETURN
                && place.projection.is_empty()
                && src.local == l
                && src.projection.is_empty()
        ) && matches!(
            body.blocks.get(bi).map(|b| &b.terminator),
            Some(Terminator::Return)
        );
        !(is_return_copy && is_rc(li) && owned[li] && flows_to_return[li])
    });

    // Aggregate locals whose every whole-local assignment is a payload
    // extraction are BORROWS: the source Result or enum node owns the
    // payload's fields, the extraction never retained them, so it must not
    // release them at death either. `gos_enum_load` also runs BEFORE its
    // arm's discriminant test, so on any other variant the local holds a
    // payload of a different shape - releasing its fields at return would
    // read one variant's words as another's.
    let mut extraction_seed = vec![false; n_locals];
    {
        // A carrier the frame was handed hands its payload over with it: a
        // callee's `Result` is the caller's value, and a channel `send` mints
        // the element's share (see `stores_aggregate_by_pointer`) for the
        // receiver to give back. So an aggregate payload taken out of one of
        // those is OWNED, not a view of a carrier something else still holds,
        // and its fields are released when it dies. A carrier the frame built
        // itself, or one reached through a reference, keeps the borrow rule.
        let mut from_owned_carrier = vec![false; n_locals];
        for block in &body.blocks {
            let Terminator::Call {
                callee,
                destination,
                ..
            } = &block.terminator
            else {
                continue;
            };
            if !destination.projection.is_empty() || (destination.local.0 as usize) >= n_locals {
                continue;
            }
            // A map's remove hands over the entry it took out of the map as a
            // channel receive does.
            let hands_over = match callee {
                Operand::FnRef { .. } => true,
                Operand::Const(ConstValue::Str(name)) => {
                    callees.is_program_fn(name)
                        || name.starts_with("gos_rt_chan_recv")
                        || name.starts_with("gos_rt_chan_try_recv")
                        || name.starts_with("gos_rt_map_pop")
                }
                _ => false,
            };
            if hands_over {
                from_owned_carrier[destination.local.0 as usize] = true;
            }
        }
        // A carrier bound to a local of its own is the same carrier the call
        // answered: `let outcome = f(..)` followed by `match outcome` reads a
        // value this frame owns exactly as matching the call's own destination
        // does, so the payload taken out of it is owned and its fields are
        // released when it dies.
        {
            let copy_edges: Vec<(usize, usize)> = body
                .blocks
                .iter()
                .flat_map(|b| &b.stmts)
                .filter_map(|stmt| {
                    if let StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Use(Operand::Copy(src)),
                    } = &stmt.kind
                        && place.projection.is_empty()
                        && src.projection.is_empty()
                        && (place.local.0 as usize) < n_locals
                        && (src.local.0 as usize) < n_locals
                    {
                        Some((place.local.0 as usize, src.local.0 as usize))
                    } else {
                        None
                    }
                })
                .collect();
            let mut changed = true;
            while changed {
                changed = false;
                for &(dest, src) in &copy_edges {
                    if from_owned_carrier[src] && !from_owned_carrier[dest] {
                        from_owned_carrier[dest] = true;
                        changed = true;
                    }
                }
            }
        }
        let extracts_owned = |args: &[Operand]| -> bool {
            matches!(
                args.first(),
                Some(Operand::Copy(p))
                    if p.projection.is_empty()
                        && (p.local.0 as usize) < n_locals
                        && from_owned_carrier[p.local.0 as usize]
            )
        };
        let mut non_extraction = vec![false; n_locals];
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign { place, rvalue } = &stmt.kind
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                {
                    match rvalue {
                        Rvalue::CallIntrinsic { name, args }
                            if matches!(
                                *name,
                                "gos_rt_result_payload"
                                    | "gos_enum_load"
                                    | "gos_enum_slot_ptr"
                                    | "gos_enum_word_addr"
                            ) =>
                        {
                            // A boxed aggregate payload is copied out of its box
                            // with a share of each counted field, whoever holds
                            // the node, so the binding owns what it holds.
                            let copies_box = *name == "gos_enum_load"
                                && !is_payload_view(args)
                                && tcx.is_boxed_payload_binding(
                                    body.locals[place.local.0 as usize].ty,
                                );
                            if copies_box || extracts_owned(args) {
                                non_extraction[place.local.0 as usize] = true;
                            } else {
                                extraction_seed[place.local.0 as usize] = true;
                            }
                        }
                        _ => non_extraction[place.local.0 as usize] = true,
                    }
                }
            }
            if let Terminator::Call {
                callee,
                args,
                destination,
                ..
            } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_locals
            {
                // `unwrap` on a carrier the frame does not own answers the
                // payload the carrier still holds - a `Map` entry's blob, say -
                // exactly as the statement-position payload reads do. The
                // aggregate that lands in the destination is a view of those
                // slots: nothing was minted for it, so nothing is released
                // when it dies.
                let payload_read = matches!(
                    callee,
                    Operand::Const(ConstValue::Str(name))
                        if matches!(name.as_str(), "gos_rt_option_unwrap" | "gos_rt_result_unwrap")
                );
                if payload_read && !extracts_owned(args) {
                    extraction_seed[destination.local.0 as usize] = true;
                } else {
                    non_extraction[destination.local.0 as usize] = true;
                }
            }
        }
        for i in 0..n_locals {
            extraction_seed[i] = extraction_seed[i] && !non_extraction[i];
        }
    }
    // Field-extract `X = Copy(Y.field)` of an RC field: X holds a fresh
    // reference to the field value, so retain it. Added after move-elision
    // filtering so it always fires - Y still owns its own copy of the field
    // and releases it when Y dies.
    //
    // `Y` may be a `&`/`&mut` parameter: `fn tags(&self) -> Vec<String> {
    // self.tags }` projects the field straight off the reference, and the
    // value the caller receives is a share of the referent's field just as it
    // is when the base is owned. The referent keeps its own, so the fields
    // are read through the pointee type.
    //
    // A value-container field (a `Map`, `Set`, `Deque`, or heap) is not one of
    // them: its handle carries no reference count, so the extract is a borrow
    // of the owner's storage and the whole ownership story is the owner's own
    // field-clone / field-release schedule. Routing one through `rc_helper`
    // would reach `gos_rt_rc_retain`, which reads a header the allocation does
    // not carry.
    for (block_idx, block) in body.blocks.iter().enumerate() {
        for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                // A region local releases nothing, so it is a view of the field.
                && !body.locals[place.local.0 as usize].region
                // A peek (`h.shards.links[0]`) reads the field in place.
                && !lent[place.local.0 as usize]
                && let Rvalue::Use(Operand::Copy(src)) = rvalue
                // A carrier field is two words by value: the binding copied out
                // of it reads the aggregate's payload share, and nothing gives
                // that binding a release of its own.
                && extracted_field_kind(tcx, body, src).is_some_and(|kind| {
                    !kind.is_value_container() && !matches!(kind, FieldRcKind::Carrier { .. })
                })
            {
                retain_sites.push((block_idx, stmt_idx, place.local, 1));
            }
        }
    }

    // A `Map` word that leaves through the return slot is the caller's to
    // free: every map-returning call books a `gos_rt_map_free` on its
    // destination. A `GosMap` carries no reference count, so when that word
    // came out of an aggregate's field the aggregate and the return slot
    // would name one table under two owners. The return slot takes a table of
    // its own instead - `gos_rt_map_field_clone` reads the slot's address and
    // writes the clone back, so the aggregate keeps the map its own release
    // schedule frees.
    let returned_map_field_sites: Vec<(usize, usize)> = {
        let mut from_map_field: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let is_map_local = |l: Local| {
            (l.0 as usize) < n_locals
                && matches!(
                    tcx.kind_of(body.locals[l.0 as usize].ty),
                    gossamer_types::TyKind::HashMap { .. }
                )
        };
        // A copy chain can cross blocks in either order, so iterate to a
        // fixpoint rather than assuming the definition comes first.
        let mut changed = true;
        while changed {
            changed = false;
            for block in &body.blocks {
                for stmt in &block.stmts {
                    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                        continue;
                    };
                    let Rvalue::Use(Operand::Copy(src)) = rvalue else {
                        continue;
                    };
                    if !place.projection.is_empty()
                        || !is_map_local(place.local)
                        || from_map_field.contains(&place.local.0)
                    {
                        continue;
                    }
                    let carries = if src.projection.is_empty() {
                        from_map_field.contains(&src.local.0)
                    } else {
                        src.projection
                            .iter()
                            .all(|p| matches!(p, crate::ir::Projection::Field(_)))
                    };
                    if carries {
                        from_map_field.insert(place.local.0);
                        changed = true;
                    }
                }
            }
        }
        let mut sites = Vec::new();
        for (block_idx, block) in body.blocks.iter().enumerate() {
            for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(src)),
                } = &stmt.kind
                    && place.local == Local::RETURN
                    && place.projection.is_empty()
                    && is_map_local(place.local)
                    && src.projection.is_empty()
                    && from_map_field.contains(&src.local.0)
                {
                    sites.push((block_idx, stmt_idx));
                }
            }
        }
        sites
    };

    // Aggregate locals that are BORROWS of a container element: the
    // `for p in &v` loop variable, whose value is `Copy`-ed from a
    // `gos_rt_vec_get_ptr` interior pointer the vec still owns. Such a
    // local must NOT release the element's RC fields - the container (or
    // the by-value aggregate that was pushed into it) owns them, so a
    // per-field release here double-frees with the owner's release. The
    // get_ptr result type is a raw element pointer, so the copy-on-load
    // never minted a balancing retain; treat the whole local as a
    // non-owning view. Mirrors `extraction_seed`, but propagates through
    // the `loopvar = Copy(get_ptr_result)` edge the loop lowering emits.
    // A lifted closure's capture prologue projects each captured value out of
    // its environment (`gos_load(__env, offset)`, `__env` being the lifted
    // body's first parameter). A closure observes the value the enclosing
    // scope holds - a struct is captured by managed reference - so the local
    // it lands in is a view of that storage, exactly as a container element
    // pointer is. Seeding it here gives it the whole non-owning treatment: no
    // share of the captured aggregate's heap fields, and no release of them.
    let capture_env_load = |block: &BasicBlock| -> Option<usize> {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
        else {
            return None;
        };
        if name != "gos_load"
            || !body.name.starts_with(gossamer_hir::LIFTED_CLOSURE_PREFIX)
            || body.arity == 0
            || !destination.projection.is_empty()
            || (destination.local.0 as usize) >= n_locals
        {
            return None;
        }
        match args.first() {
            Some(Operand::Copy(base)) if base.projection.is_empty() && base.local == Local(1) => {
                Some(destination.local.0 as usize)
            }
            _ => None,
        }
    };

    // Locals a `gos_rt_vec_get_ptr` element read or a closure-capture
    // prologue loads into: each names the CONTAINER's storage for one
    // element rather than a value of the element type, so an aggregate
    // copy sourced from one books its fields from the destination type.
    // Shared by the borrow classification and the retain booking below.
    let mut get_ptr_dest = vec![false; n_locals];
    for block in &body.blocks {
        if let Some(dest) = capture_env_load(block) {
            get_ptr_dest[dest] = true;
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
            && name == "gos_rt_vec_get_ptr"
        {
            get_ptr_dest[destination.local.0 as usize] = true;
        }
    }
    // Element views read out of a static's vector.
    let static_vec: Vec<bool> = {
        let mut loaded = vec![false; n_locals];
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::StaticLoad(_),
            } = &stmt.kind
                && place.projection.is_empty()
                && let Some(flag) = loaded.get_mut(place.local.0 as usize)
            {
                *flag = true;
            }
        }
        loaded
    };
    let mut static_view = vec![false; n_locals];
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
            && name == "gos_rt_vec_get_ptr"
            && destination.projection.is_empty()
            && let Some(Operand::Copy(vec)) = args.first()
            && static_vec
                .get(vec.local.0 as usize)
                .copied()
                .unwrap_or(false)
            && let Some(flag) = static_view.get_mut(destination.local.0 as usize)
        {
            *flag = true;
        }
    }

    let vec_borrow_agg = {
        let mut get_ptr_dest = get_ptr_dest.clone();
        for block in &body.blocks {
            if let Some(dest) = capture_env_load(block) {
                get_ptr_dest[dest] = true;
            }
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                ..
            } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_locals
                && name == "gos_rt_vec_get_ptr"
            {
                get_ptr_dest[destination.local.0 as usize] = true;
            }
        }
        // A whole-local assignment that is neither a bare `Copy` nor the
        // get_ptr terminator gives the local an owned value - disqualify.
        // Collect the copy sources so the fixpoint can require every one
        // to itself be a borrow.
        let mut disqualified = vec![false; n_locals];
        let mut copy_srcs: Vec<Vec<usize>> = vec![Vec::new(); n_locals];
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign { place, rvalue } = &stmt.kind
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                {
                    let i = place.local.0 as usize;
                    match rvalue {
                        Rvalue::Use(Operand::Copy(src))
                            if src.projection.is_empty() && (src.local.0 as usize) < n_locals =>
                        {
                            copy_srcs[i].push(src.local.0 as usize);
                        }
                        // The address of a part of a borrowed element - the
                        // aggregate half of a destructured `(k, v)` binding -
                        // names the same storage the element does, so it is a
                        // borrow exactly as the element pointer is.
                        Rvalue::BinaryOp {
                            op: BinOp::Add,
                            lhs: Operand::Copy(src),
                            rhs: Operand::Const(ConstValue::Int(_)),
                        } if src.projection.is_empty() && (src.local.0 as usize) < n_locals => {
                            copy_srcs[i].push(src.local.0 as usize);
                        }
                        _ => disqualified[i] = true,
                    }
                }
            }
            // A non-get_ptr call destination is an owned result.
            if let Terminator::Call { destination, .. } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_locals
                && !get_ptr_dest[destination.local.0 as usize]
            {
                disqualified[destination.local.0 as usize] = true;
            }
        }
        // The return place is never a view: it hands the caller a value whose
        // frame releases every field, so a copy into it takes shares of its
        // own like any owned destination.
        let mut borrow = get_ptr_dest.clone();
        // A lent copy reads the fields of a local that keeps them unchanged
        // and alive (see `Body::lent_copies`); the escape checks below still
        // give it counts of its own if it leaves the frame.
        for copy in &body.lent_copies {
            if let Some(flag) = borrow.get_mut(copy.0 as usize) {
                *flag = true;
            }
        }
        borrow[Local::RETURN.0 as usize] = false;
        // A `mut` binding is a value of its own that the program writes, so
        // it is never a view of the element it was read from.
        for (i, decl) in body.locals.iter().enumerate() {
            if decl.mutable {
                disqualified[i] = true;
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for i in 1..n_locals {
                if borrow[i] || disqualified[i] || copy_srcs[i].is_empty() {
                    continue;
                }
                if copy_srcs[i].iter().all(|&s| borrow[s]) {
                    borrow[i] = true;
                    changed = true;
                }
            }
        }
        // A view that ESCAPES the frame as a value cannot stay a view. The
        // canonical escape is storing the local back into a container
        // (`recs[k] = inst`, where `inst` was read out of `recs`): the
        // container-store releases the element's own children and then
        // adopts the value's - the very boxes the view still names, since
        // a `gos_rt_vec_get_ptr` element read minted no shares. The release
        // frees them and the adopt reads them freed. A use as a call
        // argument, an aggregate operand, or a moved value hands the same
        // storage to a site that will release it. Disqualify every such
        // local, so the copy that binds it takes shares of its own through
        // the owned-aggregate machinery. A use that only READS the local -
        // the first argument of a `reads_container_only` callee (`len`, a
        // bounds check, a lookup) - keeps the view: the callee holds no
        // pointer past the return.
        let mut escape_flags = vec![false; n_locals];
        {
            let reader_first_arg = |name: &str, pos: usize| pos == 0 && reads_container_only(name);
            let mut mark = |op: &Operand| {
                if let Operand::Copy(p) = op
                    && p.projection.is_empty()
                    && let Some(flag) = escape_flags.get_mut(p.local.0 as usize)
                {
                    *flag = true;
                }
            };
            for block in &body.blocks {
                for stmt in &block.stmts {
                    match &stmt.kind {
                        StatementKind::Assign {
                            rvalue: Rvalue::Aggregate { operands, .. },
                            ..
                        } => operands.iter().for_each(&mut mark),
                        StatementKind::Assign {
                            rvalue: Rvalue::CallIntrinsic { name, args, .. },
                            ..
                        } => {
                            for (n, a) in args.iter().enumerate() {
                                if !reader_first_arg(name, n) {
                                    mark(a);
                                }
                            }
                        }
                        // A whole-local rebind (`inst = copy_of_inst`) is the
                        // copy edge the fixpoint walks, not an escape.
                        _ => {}
                    }
                }
                if let Terminator::Call { callee, args, .. } = &block.terminator {
                    let name = match callee {
                        Operand::Const(ConstValue::Str(name)) => Some(name.as_str()),
                        _ => None,
                    };
                    if lends_views_to_program_fn(
                        body,
                        tcx,
                        callee,
                        args,
                        &get_ptr_dest,
                        &static_view,
                    ) {
                        continue;
                    }
                    for (n, a) in args.iter().enumerate() {
                        if !name.is_some_and(|name| reader_first_arg(name, n)) {
                            mark(a);
                        }
                    }
                }
            }
        }
        // A view reads the element where it lies, so it holds the value the
        // binding was given only while nothing writes the vector's storage:
        // a view read after such a write takes a value of its own.
        for (i, written) in views_written_before_read(body, tcx, callees, &borrow)
            .into_iter()
            .enumerate()
        {
            if written {
                escape_flags[i] = true;
            }
        }
        // An escaper seeded into `borrow` by the get_ptr scan stops being a
        // view here; the fixpoint below then lands every plain copy of it on
        // the owned side too, since its copy sources are no longer all
        // borrowed.
        for i in 0..n_locals {
            if escape_flags[i] {
                borrow[i] = false;
            }
        }
        // The fixpoint runs over the escape flags as well, so a plain copy
        // of a now-owned local stops seeing only borrow sources and lands
        // on the owned side with it.
        let mut changed = true;
        while changed {
            changed = false;
            for i in 1..n_locals {
                if borrow[i] || disqualified[i] || escape_flags[i] || copy_srcs[i].is_empty() {
                    continue;
                }
                if copy_srcs[i].iter().all(|&s| borrow[s]) {
                    borrow[i] = true;
                    changed = true;
                }
            }
        }
        borrow
    };

    // By-value aggregate locals (struct / tuple, not a parameter / region)
    // carrying RC fields that need per-field retain (on copy) + release (on
    // drop), since the stack-slot aggregate itself has no heap teardown.
    let agg_locals: Vec<(usize, AggFieldPaths)> = ((arity + 1)..n_locals)
        .filter(|&i| {
            !body.locals[i].region
                && !extraction_seed[i]
                && !vec_borrow_agg[i]
                && !enum_child_borrow[i]
                && !lent[i]
        })
        .filter_map(|i| {
            let fields = agg_rc_fields(body.locals[i].ty);
            if fields.is_empty() {
                None
            } else {
                Some((i, fields))
            }
        })
        .collect();

    // Locals that BORROW an aggregate carrying RC fields. A store through one
    // reaches the borrowed aggregate's own field, so the field's previous
    // value is released and the stored one retained exactly as on an owned
    // aggregate. Their fields are never released at return: the borrow owns
    // nothing.
    // By-value aggregate PARAMETERS carrying RC fields.
    //
    // The frame's copy of one is a shallow copy of its slots, so it shares
    // every field's heap value with the caller without a share of its own.
    // Everything else already treats such a frame's struct as owning its
    // fields - a field store through a `&mut` receiver releases the old
    // value and retains the new one - so the copy has to own them too, or
    // the release frees a value the caller still holds and the retained
    // one is never freed at all. Entry retains and a return release are
    // what make the two agree.
    //
    // Kept apart from `agg_locals` because a parameter must NOT be
    // zero-initialised: its slots arrive holding the caller's values.
    //
    // A parameter the body only reads is left out: the caller holds every
    // field for the whole call, so the pair would cancel, and a `Map`
    // field's retain copies the whole table.
    let param_agg_locals: Vec<(usize, AggFieldPaths)> = (1..=arity.min(n_locals.saturating_sub(1)))
        .filter(|&i| {
            !body.locals[i].region
                && !matches!(
                    tcx.kind_of(body.locals[i].ty),
                    gossamer_types::TyKind::Ref { .. }
                )
        })
        .filter_map(|i| {
            let fields = agg_rc_fields(body.locals[i].ty);
            (!fields.is_empty()).then_some((i, fields))
        })
        .filter(|(i, fields)| {
            !param_fields_only_read(body, Local(u32::try_from(*i).unwrap_or(0)), fields, callees)
        })
        .collect();

    // Dests of a bare `dest = Copy(src)` whose source is an aggregate carrying
    // RC fields, but which the ownership sets exclude (a loop's by-value
    // element extract, classified as a borrow of the container's storage).
    // The struct-copy retain below mints each heap field's share on them
    // exactly as on an owned local, so they take the RELEASE half of the
    // schedule too - zero-init, a release before a reassignment or a
    // projected overwrite, and a release at return - one release per mint.
    // They stay outside the retain-only arms keyed to the owned sets.
    let borrow_copy_agg_locals: Vec<(usize, AggFieldPaths)> = {
        let owned: std::collections::HashSet<usize> = agg_locals
            .iter()
            .chain(param_agg_locals.iter())
            .map(|(l, _)| *l)
            .collect();
        let mut minted: Vec<usize> = Vec::new();
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(src)),
                } = &stmt.kind
                    && place.projection.is_empty()
                    && src.projection.is_empty()
                    // The return place hands its fields to the caller, whose
                    // frame owns them from the copy on: a release here would
                    // free what the caller was just given.
                    && place.local.0 != 0
                    && (place.local.0 as usize) < n_locals
                    && (src.local.0 as usize) < n_locals
                    && !owned.contains(&(place.local.0 as usize))
                    // The same views the struct-copy retain skips: no share is
                    // minted for one, so none is owed back.
                    && !vec_borrow_agg[place.local.0 as usize]
                    && !extraction_seed[place.local.0 as usize]
                    && !enum_child_borrow[place.local.0 as usize]
                    && !body.locals[place.local.0 as usize].region
                    && !agg_rc_fields(body.locals[src.local.0 as usize].ty).is_empty()
                    && !minted.contains(&(place.local.0 as usize))
                {
                    minted.push(place.local.0 as usize);
                }
            }
        }
        minted
            .into_iter()
            .filter_map(|i| {
                let fields = agg_rc_fields(body.locals[i].ty);
                (!fields.is_empty()).then_some((i, fields))
            })
            .collect()
    };

    let ref_agg_locals: Vec<(usize, AggFieldPaths)> = (0..n_locals)
        .filter(|&i| {
            !body.locals[i].region
                && matches!(
                    tcx.kind_of(body.locals[i].ty),
                    gossamer_types::TyKind::Ref { .. }
                )
        })
        .filter_map(|i| {
            let fields = agg_rc_fields(pointee_of(tcx, body.locals[i].ty));
            (!fields.is_empty()).then_some((i, fields))
        })
        .collect();

    // An `Ok(v)` / `Err(v)` wrap of a payload the frame does not own owes that
    // payload's fields a share: the wrap copies the aggregate's words, and the
    // consumer's own bindings release what it hands them. None of the sets
    // above records that work - it is keyed on the payload being an extraction,
    // not on any local the pass classifies as owned - and a sibling match arm
    // built by a call is enough to leave every one of them empty, so the exit
    // has to ask for it directly. A payload the frame BUILT is excluded: it
    // owns its fields already, and a share minted for it would have no
    // releaser.
    let owes_extracted_payload_retain = body.blocks.iter().flat_map(|b| &b.stmts).any(|stmt| {
        let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } = &stmt.kind
        else {
            return false;
        };
        *name == "gos_rt_result_new"
            && args.iter().any(|op| {
                matches!(op, Operand::Copy(src)
                    if src.projection.is_empty()
                        && (src.local.0 as usize) < n_locals
                        && extraction_seed[src.local.0 as usize]
                        && !agg_rc_fields(body.locals[src.local.0 as usize].ty).is_empty())
            })
    });
    // A whole aggregate copied into the return place hands the caller a share
    // of every RC field, whatever the frame classifies its source as.
    let returns_shared_aggregate = body.blocks.iter().flat_map(|b| &b.stmts).any(|stmt| {
        matches!(&stmt.kind, StatementKind::Assign {
            place,
            rvalue: Rvalue::Use(Operand::Copy(src)),
        } if place.local == Local::RETURN
            && place.projection.is_empty()
            && src.projection.is_empty()
            && (src.local.0 as usize) < n_locals
            && !agg_rc_fields(body.locals[src.local.0 as usize].ty).is_empty())
    });
    let conditional_vec_owners: std::collections::HashSet<u32> = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                rvalue:
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_vec_free_unless_returned",
                        args,
                    },
                ..
            } => match args.first() {
                Some(Operand::Copy(p)) => Some(p.local.0),
                _ => None,
            },
            _ => None,
        })
        .collect();
    // An RC owner whose value reaches the return slot on some path still holds
    // its share of every value a reassignment replaces, and of the value it
    // holds at a return that does not hand it to the caller. Only a return
    // that copies it straight into the slot moves that share out.
    let returns_vec = matches!(
        tcx.kind_of(body.locals[Local::RETURN.0 as usize].ty),
        gossamer_types::TyKind::Vec(_)
    );
    // Return-block releases of a vector owner that the return slot may hold.
    let mut released_unless_returned: std::collections::HashSet<(usize, u32)> =
        std::collections::HashSet::new();
    let returned_owners: Vec<Local> = (0..n_locals)
        .filter(|&i| {
            (is_rc(i) || rebound[i] || is_vec_field_owner(i))
                && owned[i]
                && !moved[i]
                && flows_to_return[i]
                && !enum_child_borrow[i]
        })
        .map(|i| Local(u32::try_from(i).unwrap_or(0)))
        .collect();
    if releasable.is_empty()
        && returned_owners.is_empty()
        && retain_sites.is_empty()
        && terminator_retains.is_empty()
        && agg_locals.is_empty()
        && param_agg_locals.is_empty()
        && ref_agg_locals.is_empty()
        && returned_map_field_sites.is_empty()
        && !owes_extracted_payload_retain
        && !returns_shared_aggregate
        && conditional_vec_owners.is_empty()
    {
        return;
    }

    let releasable_set: std::collections::HashSet<u32> = releasable.iter().map(|l| l.0).collect();
    // A landing pad ends in `Resume`, not a return: the values its own code
    // made are given back there, as a return gives back the body's.
    let pad_only = pad_only_locals(body);
    let pad_code = crate::lower::builder::unwind::UnwindPads::of(body)
        .map(|pads| pads.pad_code)
        .unwrap_or_default();
    let overwrite_releasable: std::collections::HashSet<u32> = releasable_set
        .iter()
        .copied()
        .chain(returned_owners.iter().map(|l| l.0))
        .chain(conditional_vec_owners.iter().copied())
        .collect();
    let n_blocks = body.blocks.len();

    // Per-block, per-gap insertions. `gaps[b][g]` lists the retain/
    // release calls to emit just before the original statement at index
    // `g` (gap `len` = just before the terminator). Building all
    // insertions against the *original* indices and then rebuilding each
    // block in one pass keeps positions valid regardless of how many
    // statements are inserted.
    let mut gaps: Vec<Vec<Vec<(bool, Local)>>> = body
        .blocks
        .iter()
        .map(|b| vec![Vec::new(); b.stmts.len() + 1])
        .collect();

    // Parallel to `gaps`, but each entry is (is_retain, local, field_index,
    // is_weak) - a retain/release of one RC field of a by-value aggregate.
    let mut field_gaps: Vec<Vec<Vec<FieldGap>>> = body
        .blocks
        .iter()
        .map(|b| vec![Vec::new(); b.stmts.len() + 1])
        .collect();

    for (bi, si) in &returned_map_field_sites {
        field_gaps[*bi][si + 1].push((true, Local::RETURN, Vec::new(), FieldRcKind::Map));
    }

    for bi in 0..n_blocks {
        let len = body.blocks[bi].stmts.len();
        // A static cell takes a share of every RC-managed value it
        // stores. The cell outlives the storing frame, and the frame's
        // own reference is given back later (before a rebind, or at
        // scope end), so without this retain the count reaches zero and
        // frees the object while the cell still names it - every later
        // read of the static then loads from freed memory.
        for (si, stmt) in body.blocks[bi].stmts.iter().enumerate() {
            if let StatementKind::StaticStore {
                value: Operand::Copy(p),
                ..
            } = &stmt.kind
                && p.projection.is_empty()
                && (p.local.0 as usize) < n_locals
                && tcx.is_rc_managed(body.locals[p.local.0 as usize].ty)
            {
                gaps[bi][si].push((true, p.local));
            }
            if let StatementKind::StaticStore {
                target,
                value: Operand::Copy(p),
            } = &stmt.kind
                && let Some(kind) = carrier_field_kind(tcx, target.ty)
            {
                field_gaps[bi][si].push((true, p.local, Vec::new(), kind));
            }
        }
        // Release before each stmt-position reassignment of an owner - for
        // ANY rvalue, not just `gos_rc_alloc`. A named binding rebound in a
        // loop (`let t = build(d)`, where the build result is `Copy`-ed into
        // `t`) must release the previous iteration's value before it is
        // overwritten, or every iteration's value leaks until the function
        // returns. The entry zero-init makes the first release (of the
        // null initial value) safe; on the loop back-edge the incoming value
        // is the previous iteration's owned object, which is then freed.
        for (si, stmt) in body.blocks[bi].stmts.iter().enumerate() {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
                && overwrite_releasable.contains(&place.local.0)
                && !copyback_sites.contains(&(bi, si))
                && !(conditional_vec_owners.contains(&place.local.0)
                    && matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0)))))
            {
                gaps[bi][si].push((false, place.local));
            }
        }
        // Release before a Call-terminator reassignment of an owner - unless
        // the call *consumes* the old value of that same local. The in-place
        // string builder `s = gos_rt_str_concat_drop_a(s, frag)` reads `s`,
        // appends in place (or reallocates and frees the old buffer), and
        // returns the result: it already owns/frees the old `s`, so releasing
        // it here would read freed memory and double-free.
        if let Terminator::Call {
            destination,
            callee,
            args,
            ..
        } = &body.blocks[bi].terminator
            && destination.projection.is_empty()
            && overwrite_releasable.contains(&destination.local.0)
        {
            let self_consuming = matches!(callee, Operand::Const(ConstValue::Str(n)) if is_self_consuming_append(n))
                && matches!(args.first(), Some(Operand::Copy(p)) if p.projection.is_empty() && p.local == destination.local);
            if !self_consuming {
                gaps[bi][len].push((false, destination.local));
            }
        }
        // Retain element/value before a consuming container/channel call.
        // (recorded in `terminator_retains`)
        // Release every owner at each return.
        if matches!(body.blocks[bi].terminator, Terminator::Return) {
            for &local in &releasable {
                gaps[bi][len].push((false, local));
            }
            for &local in &returned_owners {
                let moved_out = body.blocks[bi].stmts.iter().any(|stmt| {
                    matches!(
                        &stmt.kind,
                        StatementKind::Assign {
                            place,
                            rvalue: Rvalue::Use(Operand::Copy(src)),
                        } if place.local == Local::RETURN
                            && place.projection.is_empty()
                            && src.local == local
                            && src.projection.is_empty()
                    )
                });
                if !moved_out {
                    // A vector extracted from a field can reach the slot
                    // through a copy in another block (a `match` arm's
                    // result): the slot then holds the share, which only the
                    // vector's identity tells at the return.
                    if is_vec_field_owner(local.0 as usize) && returns_vec {
                        released_unless_returned.insert((bi, local.0));
                    }
                    gaps[bi][len].push((false, local));
                }
            }
        }
    }
    // Retain each acquisition. For whole-local reassignment of an owner, mint
    // the replacement share before releasing the previous value. The source
    // can be a child borrowed from that previous value, as in
    // `cursor = next` while walking a recursive list. Releasing `cursor`
    // first recursively reclaims `next`, so a retain after the copy reads a
    // dangling pointer. Other acquisition forms retain after the statement as
    // before.
    // An element read out of a sequence (`v[0]` of a `Vec<Vec<T>>`, the box
    // a `MutexCell::get` answers) borrows the sequence's own share. A copy of
    // it that flows into the return hands the caller a share, so it takes one;
    // the sequence still gives its own back when it is freed.
    let element_reads: Vec<bool> = {
        let mut reads = vec![false; n_locals];
        for block in &body.blocks {
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                ..
            } = &block.terminator
                && name.starts_with("gos_rt_vec_get")
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_locals
                && matches!(
                    tcx.kind_of(body.locals[destination.local.0 as usize].ty),
                    gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
                )
            {
                reads[destination.local.0 as usize] = true;
            }
        }
        reads
    };
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && src.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && (src.local.0 as usize) < n_locals
                && element_reads[src.local.0 as usize]
                && flows_to_return[place.local.0 as usize]
                && !owned[src.local.0 as usize]
                && !retain_sites
                    .iter()
                    .any(|&(b, st, rl, _)| b == bi && st == si && rl == src.local)
            {
                join_retains.push((bi, si, src.local));
            }
        }
    }
    for (bi, si, l) in join_retains {
        if !moved[l.0 as usize]
            && !const_init_only[l.0 as usize]
            && !retain_sites
                .iter()
                .any(|&(b, st, rl, _)| b == bi && st == si && rl == l)
        {
            retain_sites.push((bi, si, l, 1));
        }
    }
    for (bi, si, local, count) in &retain_sites {
        let retain_gap = if matches!(
            body.blocks[*bi].stmts.get(*si),
            Some(Statement {
                kind:
                    StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Use(Operand::Copy(src)),
                    },
                ..
            }) if place.projection.is_empty()
                && src.projection.is_empty()
                && overwrite_releasable.contains(&place.local.0)
        ) {
            *si
        } else {
            *si + 1
        };
        for _ in 0..*count {
            gaps[*bi][retain_gap].push((true, *local));
        }
    }
    // Retain consuming-call arguments just before the terminator.
    for (bi, local) in &terminator_retains {
        let len = body.blocks[*bi].stmts.len();
        gaps[*bi][len].push((true, *local));
    }
    for (bi, local, path, kind) in &terminator_field_retains {
        let len = body.blocks[*bi].stmts.len();
        field_gaps[*bi][len].push((true, *local, path.clone(), *kind));
    }

    // Locals a call answers into. A container constructor's own answer is
    // freed by `insert_container_frees`, and a by-value parameter by the
    // caller, so an aggregate handed one as a `Map` field operand would name
    // the table its source frees. The field takes a table of its own instead -
    // a map cannot be co-owned. Keyed on the destination FIELD's kind rather
    // than the source local's type: a collection constructor normalises its
    // destination to the handle word.
    let call_dest = call_destinations(body);

    // Locals holding a word read out of an owned aggregate's field, or out of
    // a view of storage someone else owns (a container element, a payload, an
    // enum child). The owner still frees that field at its own death, so a
    // store handing the word on has to give the destination a share of its
    // own and leave the word itself unreleased.
    let borrows_owned_field: Vec<bool> = {
        let owners: std::collections::HashSet<usize> = agg_locals
            .iter()
            .chain(param_agg_locals.iter())
            .chain(ref_agg_locals.iter())
            .chain(borrow_copy_agg_locals.iter())
            .map(|(l, _)| *l)
            .chain(
                (0..n_locals)
                    .filter(|&i| vec_borrow_agg[i] || extraction_seed[i] || enum_child_borrow[i]),
            )
            .collect();
        let mut out = vec![false; n_locals];
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(src)),
                } = &stmt.kind
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                    && !src.projection.is_empty()
                    && src
                        .projection
                        .iter()
                        .all(|p| matches!(p, crate::ir::Projection::Field(_)))
                    && owners.contains(&(src.local.0 as usize))
                {
                    out[place.local.0 as usize] = true;
                }
            }
        }
        out
    };

    // An aggregate taken out of a carrier whose box owns the payload's children
    // (the structural meta) is a copy of words the box keeps, so a destination
    // that releases its fields at death takes shares of its own first.
    let owns_extracted_payload = |l: Local| {
        let i = l.0 as usize;
        i < n_locals
            && agg_locals
                .iter()
                .chain(borrow_copy_agg_locals.iter())
                .any(|(owner, _)| *owner == i)
            && tcx
                .rc_meta(&format!(
                    "gos_rc_meta_boxaggr_{}",
                    body.locals[i].ty.as_u32()
                ))
                .is_some()
    };

    // Carriers whose payload is a counted blob that keeps its own children: a
    // runtime answer of one, a holder its type makes one, and a bare copy of
    // either. A binding that extracts such a payload and gives its fields
    // back at its death takes a share of each.
    let mut blob_carrier: Vec<bool> = (0..n_locals)
        .map(|i| is_option_slot_holder(tcx, body.locals[i].ty))
        .collect();
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
            && answers_counted_blob(name, destination.local, body, tcx)
        {
            blob_carrier[destination.local.0 as usize] = true;
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && src.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && (src.local.0 as usize) < n_locals
                && blob_carrier[src.local.0 as usize]
                && !blob_carrier[place.local.0 as usize]
            {
                blob_carrier[place.local.0 as usize] = true;
                changed = true;
            }
        }
    }
    let extracts_from_blob = |l: Local, args: &[Operand]| {
        let i = l.0 as usize;
        i < n_locals
            && agg_locals
                .iter()
                .chain(borrow_copy_agg_locals.iter())
                .any(|(owner, _)| *owner == i)
            && matches!(args.first(), Some(Operand::Copy(c))
                if c.projection.is_empty()
                    && blob_carrier.get(c.local.0 as usize).copied().unwrap_or(false))
    };

    let copy_sources = sole_copy_sources(body);
    // Field-level retain/release for by-value aggregate locals: release the
    // previous value's RC fields before any reassignment (null-safe on the
    // first assignment via the entry zero-init), retain the shared fields after
    // a struct copy, and release every aggregate's fields at return.
    for (bi, block) in body.blocks.iter().enumerate() {
        let len = block.stmts.len();
        for (si, stmt) in block.stmts.iter().enumerate() {
            // Projected field store `agg.field = value` on a managed
            // aggregate local: release the field's previous buffer
            // before the store and retain the stored value after it.
            // The RHS temp keeps its own cleanup (ctor-free / scope
            // release) and the aggregate's field-death free owns the
            // new share, so each reference is freed exactly once.
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && !place.projection.is_empty()
                && place
                    .projection
                    .iter()
                    .all(|p| matches!(p, crate::ir::Projection::Field(_)))
                && (agg_locals.iter().any(|(l, _)| *l == place.local.0 as usize)
                    || param_agg_locals
                        .iter()
                        .any(|(l, _)| *l == place.local.0 as usize)
                    || ref_agg_locals
                        .iter()
                        .any(|(l, _)| *l == place.local.0 as usize)
                    || borrow_copy_agg_locals
                        .iter()
                        .any(|(l, _)| *l == place.local.0 as usize))
            {
                // A source whose single consuming read is this store hands
                // its own reference to the field: the retain that would mint
                // a second one is dropped for the same reason the whole-local
                // move drops it, and the field's death frees the one share
                // that arrived.
                // A carrier the frame empties right after the store has
                // handed its share over the same way.
                let source_moved = matches!(
                    rvalue,
                    Rvalue::Use(Operand::Copy(src))
                        if src.projection.is_empty()
                            && (src.local.0 as usize) < moved.len()
                            && (moved[src.local.0 as usize]
                                || emptied_right_after(&block.stmts, si, src.local))
                );
                // A map cannot be co-owned, so the after-store "retain" is a
                // clone of the field's own. It is owed only when the source
                // local keeps a release of the original - a source with no
                // booked release hands its map over, and a clone would strand
                // the moved-in one with no owner.
                let map_source_kept = matches!(
                    rvalue,
                    Rvalue::Use(Operand::Copy(src))
                        if src.projection.is_empty()
                            && ((src.local.0 as usize) < n_locals
                                && (releasable_set.contains(&src.local.0)
                                    || borrows_owned_field[src.local.0 as usize]))
                );
                let path: Vec<u32> = place
                    .projection
                    .iter()
                    .map(|p| match p {
                        crate::ir::Projection::Field(i) => *i,
                        _ => 0,
                    })
                    .collect();
                // A store whose path names a nested aggregate writes every RC
                // leaf beneath it, so each one is what the gap pair is owed:
                // the old leaf goes back before the store and the destination
                // takes a share of the new one after it. Keying only on an
                // exact leaf match left `outer.inner = Inner::new(..)`
                // balancing nothing, so the source's own end-of-scope release
                // freed what the field had just been handed.
                let leaves: Vec<(Vec<u32>, FieldRcKind)> = agg_locals
                    .iter()
                    .chain(param_agg_locals.iter())
                    .chain(ref_agg_locals.iter())
                    .chain(borrow_copy_agg_locals.iter())
                    .find(|(l, _)| *l == place.local.0 as usize)
                    .map(|(_, fields)| {
                        fields
                            .iter()
                            .filter(|(p, _)| p.starts_with(path.as_slice()))
                            .map(|(p, k)| (p.clone(), *k))
                            .collect()
                    })
                    .unwrap_or_default();
                for (leaf, kind) in leaves {
                    field_gaps[bi][si].push((false, place.local, leaf.clone(), kind));
                    // A leaf reached below the stored path belongs to the
                    // sub-aggregate the source still releases at its own
                    // death, so the destination takes a share of every kind -
                    // a value container's being a table of its own.
                    let nested = leaf.len() > path.len();
                    let wants_retain = if kind.is_value_container() && !nested {
                        map_source_kept
                    } else {
                        !source_moved
                    };
                    if wants_retain {
                        // The field's share is minted right here, so the
                        // value is named once more than the frame accounts
                        // for whenever the copy already minted one of its own
                        // or the frame keeps no release to balance it.
                        if matches!(kind, FieldRcKind::Vec | FieldRcKind::Rc)
                            && !nested
                            && let Rvalue::Use(Operand::Copy(src)) = rvalue
                            && src.projection.is_empty()
                            && (src.local.0 as usize) < n_locals
                        {
                            let copy_minted = retain_sites
                                .iter()
                                .any(|&(rb, rs, l, _)| rb == bi && rs == si && l == src.local);
                            // A binding that is only a bare copy of another
                            // local names that local's value, so the frame
                            // keeps a release whenever the copied-from local
                            // has one.
                            let frame_keeps = copy_chain(&copy_sources, src.local).any(|l| {
                                releasable_set.contains(&l.0)
                                    || vec_released.contains(&l.0)
                                    || borrows_owned_field[l.0 as usize]
                            });
                            // A by-value parameter books no release because
                            // the caller keeps its share, not because the
                            // frame hands one over: the field's share is the
                            // retain alone.
                            let caller_keeps = copy_chain(&copy_sources, src.local)
                                .any(|l| (1..=body.arity as usize).contains(&(l.0 as usize)));
                            if copy_minted || (!frame_keeps && !caller_keeps) {
                                gaps[bi][si + 1].push((false, src.local));
                            }
                        }
                        field_gaps[bi][si + 1].push((true, place.local, leaf, kind));
                    }
                }
            }
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
            {
                // Release the previous value's RC fields before reassigning an
                // owned aggregate local (null-safe first time via zero-init).
                if let Some((_, fields)) = agg_locals
                    .iter()
                    .chain(param_agg_locals.iter())
                    .chain(borrow_copy_agg_locals.iter())
                    .find(|(l, _)| *l == place.local.0 as usize)
                {
                    for (f, w) in fields {
                        field_gaps[bi][si].push((false, place.local, f.clone(), *w));
                    }
                }
                // Struct copy `dest = Copy(src)` where `src` is an aggregate:
                // `dest` shares each RC field pointer, so retain them after the
                // copy. Keyed on the SOURCE being an aggregate (not on `dest`
                // being a managed local) so a copy into the return slot - which
                // transfers the value to the caller while the source local is
                // released at this return - keeps the fields alive.
                //
                // A destination that is a view of storage someone else owns - a
                // container element, a lifted closure's environment slot - is
                // excluded: it releases nothing, so a share minted here would
                // have no releaser, and a `Map` field's share is a clone of the
                // whole table.
                //
                // A region local is a view too: loop-region eligibility keeps
                // its source alive for the whole iteration, and the region
                // releases nothing at its death, so it takes no share.
                // Nested tuple bindings can copy from an element pointer plus
                // a byte offset. That is the same borrowed aggregate read as
                // a plain copy and must acquire its fields before cleanup.
                let copied_aggregate = match rvalue {
                    Rvalue::Use(Operand::Copy(src)) => Some(src),
                    Rvalue::BinaryOp {
                        op: BinOp::Add,
                        lhs: Operand::Copy(src),
                        rhs: Operand::Const(ConstValue::Int(_)),
                    } if (src.local.0 as usize) < n_locals
                        && get_ptr_dest[src.local.0 as usize] =>
                    {
                        Some(src)
                    }
                    _ => None,
                };
                if let Some(src) = copied_aggregate
                    && src.projection.is_empty()
                    && (src.local.0 as usize) < body.locals.len()
                    && !body.locals[place.local.0 as usize].region
                    && !vec_borrow_agg[place.local.0 as usize]
                    && !extraction_seed[place.local.0 as usize]
                    && !enum_child_borrow[place.local.0 as usize]
                {
                    // The fields come from the source's type when it is an
                    // aggregate. A for-loop element is a bare copy of the
                    // `gos_rt_vec_get_ptr` slot address, which is an i64
                    // local with no aggregate fields of its own, so the
                    // destination's own type says which fields the words
                    // name - booking nothing there left an owned element
                    // with releases and no retains.
                    let src_local = src.local.0 as usize;
                    let fields = match agg_rc_fields(body.locals[src_local].ty) {
                        f if !f.is_empty() => f,
                        _ if get_ptr_dest[src_local] => {
                            agg_rc_fields(body.locals[place.local.0 as usize].ty)
                        }
                        _ => Vec::new(),
                    };
                    for (f, w) in fields {
                        field_gaps[bi][si + 1].push((true, place.local, f, w));
                    }
                }
                // `dest = Repeat(Copy(src))` fills every slot with the same
                // words, so each slot names the source aggregate's field
                // pointers. The destination releases each slot's fields at its
                // death, so every slot takes a share of its own here - a value
                // container a table of its own, exactly as the whole-aggregate
                // copy above does. A vector field is the exception: the backends
                // give each slot a copy of it. A repeated value that IS the managed thing
                // rather than an aggregate holding one is minted per slot by
                // the operand pass instead, which is what the empty field walk
                // says.
                if let Rvalue::Repeat {
                    value: Operand::Copy(src),
                    ..
                } = rvalue
                    && src.projection.is_empty()
                    && (src.local.0 as usize) < body.locals.len()
                    && !agg_rc_fields(body.locals[src.local.0 as usize].ty).is_empty()
                    && !body.locals[place.local.0 as usize].region
                    && !vec_borrow_agg[place.local.0 as usize]
                    && !extraction_seed[place.local.0 as usize]
                    && !enum_child_borrow[place.local.0 as usize]
                {
                    for (f, w) in agg_rc_fields(body.locals[place.local.0 as usize].ty) {
                        if !matches!(w, FieldRcKind::Vec) {
                            field_gaps[bi][si + 1].push((true, place.local, f, w));
                        }
                    }
                }
                // Sub-aggregate field extract `dest = Copy(src.field)` where
                // the extracted value is itself a by-value struct/tuple: `dest`
                // becomes its own agg-local and releases its nested RC fields at
                // death, so it must retain its share here. Keyed on DEST's type
                // (the extracted sub-aggregate). A direct RC-field extract (dest
                // is a `String`/`Vec`) has no aggregate RC fields, so this is a
                // no-op there - those are retained by the owned-extract path.
                // A `Deref` step is the same sharing copy: `dest = Copy(*r)`
                // reads the struct the reference names into a local that owns
                // its own share of what the words point at.
                if let Rvalue::Use(Operand::Copy(src)) = rvalue
                    && !src.projection.is_empty()
                    && src.projection.iter().all(|p| {
                        matches!(
                            p,
                            crate::ir::Projection::Field(_)
                                | crate::ir::Projection::Deref
                                | crate::ir::Projection::Index(_)
                        )
                    })
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < body.locals.len()
                    && !body.locals[place.local.0 as usize].region
                    && !lent[place.local.0 as usize]
                {
                    for (f, w) in agg_rc_fields(body.locals[place.local.0 as usize].ty) {
                        field_gaps[bi][si + 1].push((true, place.local, f, w));
                    }
                }
                // Each copied aggregate operand takes its share in the new
                // storage. Value-container clones replace their handle slot,
                // so they must update the destination rather than a borrowed
                // source that another owner still holds.
                if let Rvalue::Aggregate { operands, .. } = rvalue
                    && !lent[place.local.0 as usize]
                {
                    for (index, op) in operands.iter().enumerate() {
                        if let Operand::Copy(src) = op
                            && src.projection.is_empty()
                            && (src.local.0 as usize) < body.locals.len()
                            && !body.locals[place.local.0 as usize].region
                        {
                            for (f, w) in agg_rc_fields(body.locals[src.local.0 as usize].ty) {
                                let mut path = vec![u32::try_from(index).expect("aggregate index")];
                                path.extend(f);
                                field_gaps[bi][si + 1].push((true, place.local, path, w));
                            }
                        }
                    }
                    // A bare `Map` operand whose source keeps its table - a
                    // call's own answer, a parameter, or a word read out of an
                    // owned aggregate's field - still frees that table, so the
                    // field takes one of its own rather than a second owner of
                    // the same.
                    if place.projection.is_empty() {
                        for (idx, op) in operands.iter().enumerate() {
                            let Operand::Copy(src) = op else { continue };
                            if !src.projection.is_empty()
                                || (src.local.0 as usize) >= n_locals
                                || !(container_source_keeps_own(tcx, body, src.local, &call_dest)
                                    || borrows_owned_field[src.local.0 as usize]
                                    || matches!(
                                        tcx.kind_of(body.locals[src.local.0 as usize].ty),
                                        gossamer_types::TyKind::JsonValue
                                    ))
                            {
                                continue;
                            }
                            let path = vec![u32::try_from(idx).unwrap_or(0)];
                            let owns = agg_locals
                                .iter()
                                .chain(param_agg_locals.iter())
                                .chain(borrow_copy_agg_locals.iter())
                                .find(|(l, _)| *l == place.local.0 as usize)
                                .and_then(|(_, fields)| {
                                    fields.iter().find_map(|(p, k)| {
                                        (*p == path && k.is_value_container()).then_some(*k)
                                    })
                                });
                            if let Some(kind) = owns {
                                field_gaps[bi][si + 1].push((true, place.local, path, kind));
                            }
                        }
                    }
                }
                // `Ok(v)` / `Err(v)` / `Some(v)` with a by-value aggregate
                // payload: `gos_rt_result_new` heap-copies the aggregate's
                // words, so the payload copy shares each of the source's RC /
                // Vec field pointers. The extraction site (`?`, `unwrap`,
                // `unwrap_or`) hands those fields to the consumer's own
                // bindings, whose at-death releases balance the payload's
                // share - so retain the fields here, after the wrap, leaving
                // them alive past the source aggregate's own field release.
                // A payload boxed under its structural meta is a counted blob
                // that retains the payload's children itself, and the box's
                // release gives them back, so no share is minted for it here.
                if let Rvalue::CallIntrinsic { name, args } = rvalue
                    && *name == "gos_rt_result_payload"
                    && (owns_extracted_payload(place.local)
                        || extracts_from_blob(place.local, args))
                {
                    for (f, w) in agg_rc_fields(body.locals[place.local.0 as usize].ty) {
                        field_gaps[bi][si + 1].push((true, place.local, f, w));
                    }
                }
                if let Rvalue::CallIntrinsic { name, args } = rvalue
                    && *name == "gos_rt_result_new"
                {
                    let box_owns_children = |ty: gossamer_types::Ty| {
                        tcx.rc_meta(&format!("gos_rc_meta_boxaggr_{}", ty.as_u32()))
                            .is_some()
                    };
                    for op in args {
                        if let Operand::Copy(src) = op
                            && src.projection.is_empty()
                            && (src.local.0 as usize) < body.locals.len()
                            && !box_owns_children(body.locals[src.local.0 as usize].ty)
                        {
                            // The fields come from the source's type when it
                            // is an aggregate. A for-loop element is a bare
                            // copy of the `gos_rt_vec_get_ptr` slot address,
                            // an i64 local with no aggregate fields of its
                            // own, so the destination's own type says which
                            // fields the words name - booking nothing there
                            // left an owned element with releases and no
                            // retains.
                            let src_local = src.local.0 as usize;
                            let fields = match agg_rc_fields(body.locals[src_local].ty) {
                                f if !f.is_empty() => f,
                                _ if get_ptr_dest[src_local] => {
                                    agg_rc_fields(body.locals[place.local.0 as usize].ty)
                                }
                                _ => Vec::new(),
                            };
                            for (f, w) in fields {
                                field_gaps[bi][si + 1].push((true, src.local, f, w));
                            }
                        }
                    }
                }
            }
        }
        if matches!(block.terminator, Terminator::Return) {
            for (li, fields) in agg_locals
                .iter()
                .chain(param_agg_locals.iter())
                .chain(borrow_copy_agg_locals.iter())
            {
                let local = Local(u32::try_from(*li).unwrap_or(0));
                for (f, w) in fields {
                    field_gaps[bi][len].push((false, local, f.clone(), *w));
                }
            }
        }
        // A call that reassigns an owned aggregate local (`h = make()`) must
        // release the previous value's RC fields first - the statement-position
        // release above only sees `Assign`, not a call-terminator destination.
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
            && let Some((_, fields)) = agg_locals
                .iter()
                .chain(param_agg_locals.iter())
                .chain(borrow_copy_agg_locals.iter())
                .find(|(l, _)| *l == destination.local.0 as usize)
        {
            for (f, w) in fields {
                field_gaps[bi][len].push((false, destination.local, f.clone(), *w));
            }
        }
        // A slot load into an owned aggregate local - the `(k, v)` a loop
        // binds from a sequence element - copies words the container still
        // owns, so the binding takes its own share of every RC field the copy
        // now names. The release booked for the local at its death balances
        // it. The retain lands at the head of the call's successor, where the
        // loaded value first exists.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            target: Some(succ),
            ..
        } = &block.terminator
            && name == "gos_load"
            && destination.projection.is_empty()
            && let Some((_, fields)) = agg_locals
                .iter()
                .find(|(l, _)| *l == destination.local.0 as usize)
        {
            let succ = succ.0 as usize;
            for (f, w) in fields {
                field_gaps[succ][0].push((true, destination.local, f.clone(), *w));
            }
        }
        // An element read (`gos_rt_vec_get_ptr`) whose destination ends up
        // OWNED takes its shares where the value first exists, the head of
        // the call's successor. The destination aliases the container's
        // slot, so without this an escaping read-out (`inst = recs[k]`)
        // carries fields the container still owns, and the teardown frees
        // them under it. A destination left a view, or lent to a call that
        // only reads it, books nothing: the container keeps its share.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            target: Some(succ),
            ..
        } = &block.terminator
            && name == "gos_rt_vec_get_ptr"
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
        {
            let di = destination.local.0 as usize;
            if !vec_borrow_agg[di] && !lent[di] {
                for (f, w) in agg_rc_fields(body.locals[di].ty) {
                    field_gaps[succ.0 as usize][0].push((true, destination.local, f, w));
                }
            }
        }
        // Both unchecked extraction and `unwrap` answer words a carrier's box
        // keeps. An owning destination takes its shares at the successor.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            target: Some(succ),
            ..
        } = &block.terminator
            && matches!(
                name.as_str(),
                "gos_rt_result_unwrap" | "gos_rt_option_unwrap" | "gos_rt_result_payload"
            )
            && destination.projection.is_empty()
            && owns_extracted_payload(destination.local)
        {
            for (f, w) in agg_rc_fields(body.locals[destination.local.0 as usize].ty) {
                field_gaps[succ.0 as usize][0].push((true, destination.local, f, w));
            }
        }
    }

    // The frame's own share of each by-value aggregate parameter's RC
    // fields, taken before anything reads them. Pushed at the entry
    // block's first gap so it precedes every use, including a field store
    // in the entry block itself.
    let has_entry_gap = field_gaps.first().is_some_and(|block| !block.is_empty());
    for (li, fields) in param_agg_locals.iter().filter(|_| has_entry_gap) {
        for (f, w) in fields {
            field_gaps[0][0].push((true, Local(u32::try_from(*li).unwrap_or(0)), f.clone(), *w));
        }
    }

    // A landing pad ends in `Resume`, not a return: the values its own code
    // made, which nothing in the pad gives back, are given back there, as a
    // return gives back the body's. Decided once every other release is
    // placed, so none is given back twice.
    if !pad_only.is_empty() {
        let still_owned = pad_owned_at_resume(body, &pad_code, &pad_only, &gaps, &field_gaps);
        for (bi, owned) in still_owned {
            let len = body.blocks[bi].stmts.len();
            for &local in &releasable {
                if owned.contains(&local) {
                    gaps[bi][len].push((false, local));
                }
            }
            for (li, fields) in agg_locals.iter().chain(borrow_copy_agg_locals.iter()) {
                let local = Local(u32::try_from(*li).unwrap_or(0));
                if !owned.contains(&local) {
                    continue;
                }
                for (f, w) in fields {
                    field_gaps[bi][len].push((false, local, f.clone(), *w));
                }
            }
        }
    }

    // Pre-allocate one unit-typed local per emitted retain/release call.
    let total_calls: usize = gaps.iter().flatten().map(Vec::len).sum::<usize>()
        + field_gaps.iter().flatten().map(Vec::len).sum::<usize>();
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let mut next_unit = body.locals.len();
    for _ in 0..total_calls {
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
    }

    // Rebuild each block: zero-init owners at entry, then interleave the
    // gap insertions with the original statements.
    for bi in 0..n_blocks {
        let span = body.blocks[bi].span;
        let orig: Vec<Statement> = std::mem::take(&mut body.blocks[bi].stmts);
        let block_gaps = std::mem::take(&mut gaps[bi]);
        let block_field_gaps = std::mem::take(&mut field_gaps[bi]);
        // This block's own insertions, not the body's: reserving the body's
        // total in every block grows with blocks times calls.
        let inserted = block_gaps.iter().map(Vec::len).sum::<usize>()
            + block_field_gaps.iter().map(Vec::len).sum::<usize>();
        let mut new_stmts: Vec<Statement> = Vec::with_capacity(orig.len() + inserted);
        // Entry block: zero-init releasable owners so every release is
        // null-safe regardless of the path taken to it.
        if bi == 0 {
            for &local in releasable.iter().chain(&returned_owners) {
                new_stmts.push(Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(local),
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    },
                    span,
                    inlined: None,
                });
            }
            // Zero-init each aggregate local's RC field slots so the
            // release-before-reassignment reads null (a no-op) on the first
            // assignment instead of dereferencing an uninitialised slot.
            for (li, fields) in agg_locals.iter().chain(borrow_copy_agg_locals.iter()) {
                for (f, _) in fields {
                    new_stmts.push(Statement {
                        kind: StatementKind::Assign {
                            place: Place {
                                local: Local(u32::try_from(*li).unwrap_or(0)),
                                projection: f
                                    .iter()
                                    .map(|idx| crate::ir::Projection::Field(*idx))
                                    .collect(),
                            },
                            rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                        },
                        span,
                        inlined: None,
                    });
                }
            }
        }
        let mut orig_iter = orig.into_iter();
        for g in 0..block_gaps.len() {
            // Emit retains before releases at each gap: a value copied
            // out (e.g. into the return slot) must be retained before the
            // at-return releases of its aliasing locals, or those
            // releases would free it before the caller's reference is
            // minted.
            for pass_retain in [true, false] {
                for &(is_retain, local) in &block_gaps[g] {
                    if is_retain != pass_retain {
                        continue;
                    }
                    // A `Weak<T>` local is weak-counted: route its
                    // retain/release through the weak helpers so the
                    // payload's strong lifetime is unaffected and the
                    // allocation frees only when both counts reach zero.
                    let name = if let Some(share) = table_shares.get(&local.0)
                        && is_retain
                    {
                        share
                    } else if (local.0 as usize) < body.locals.len() {
                        rc_helper(tcx, body.locals[local.0 as usize].ty, is_retain)
                    } else if is_retain {
                        "gos_rt_rc_retain"
                    } else {
                        "gos_rt_rc_release"
                    };
                    let dest = Local(u32::try_from(next_unit).expect("local overflow"));
                    next_unit += 1;
                    if !is_retain
                        && g + 1 == block_gaps.len()
                        && released_unless_returned.contains(&(bi, local.0))
                    {
                        new_stmts.push(Statement {
                            kind: StatementKind::Assign {
                                place: Place::local(dest),
                                rvalue: Rvalue::CallIntrinsic {
                                    name: "gos_rt_vec_free_unless_returned",
                                    args: vec![
                                        Operand::Copy(Place::local(local)),
                                        Operand::Copy(Place::local(Local::RETURN)),
                                    ],
                                },
                            },
                            span,
                            inlined: None,
                        });
                        continue;
                    }
                    new_stmts.push(rc_call_stmt(name, dest, local, span));
                }
                for (is_retain, local, path, kind) in &block_field_gaps[g] {
                    if *is_retain != pass_retain {
                        continue;
                    }
                    // A `String` field takes the typed string helpers, which
                    // read its header rather than first ruling out a foreign
                    // C string the way the generic release must.
                    let string_field = matches!(kind, FieldRcKind::Rc)
                        && body
                            .locals
                            .get(local.0 as usize)
                            .and_then(|decl| holder_copies::field_ty_at(tcx, decl.ty, path))
                            .is_some_and(|t| {
                                matches!(tcx.kind_of(t), gossamer_types::TyKind::String)
                            });
                    let name = match (*is_retain, *kind) {
                        (true, FieldRcKind::Rc) if string_field => "gos_rt_str_retain_typed",
                        (false, FieldRcKind::Rc) if string_field => "gos_rt_str_free_typed",
                        (true, FieldRcKind::Rc) => "gos_rt_rc_retain",
                        (false, FieldRcKind::Rc) => "gos_rt_rc_release",
                        (true, FieldRcKind::Weak) => "gos_rt_rc_weak_retain",
                        (false, FieldRcKind::Weak) => "gos_rt_rc_weak_release",
                        (true, FieldRcKind::Vec) => "gos_rt_vec_retain",
                        (false, FieldRcKind::Vec) => "gos_rt_vec_free",
                        (true, FieldRcKind::Carrier { .. }) => "gos_rt_result_payload_retain",
                        (false, FieldRcKind::Carrier { .. }) => "gos_rt_result_payload_release",
                        (retain, kind @ (FieldRcKind::Iter | FieldRcKind::IterPair)) => {
                            let (share, release) = kind.helpers();
                            if retain { share } else { release }
                        }
                        (retain, other) => match other.value_container_helpers() {
                            Some((clone, release)) => {
                                if retain {
                                    clone
                                } else {
                                    release
                                }
                            }
                            None => unreachable!("every non-value-container kind is matched above"),
                        },
                    };
                    let dest = Local(u32::try_from(next_unit).expect("local overflow"));
                    next_unit += 1;
                    let mut stmt = field_rc_call_stmt(name, dest, *local, path, span);
                    push_carrier_kinds(&mut stmt, *kind);
                    new_stmts.push(stmt);
                }
            }
            if let Some(stmt) = orig_iter.next() {
                new_stmts.push(stmt);
            }
        }
        body.blocks[bi].stmts = new_stmts;
    }
}

/// Runtime calls that take ownership of an RC-managed argument (it
/// outlives the call), so the argument is a move, not a borrow. Missing
/// one would free a value the container/channel still references; an
/// extra one only leaks. Keep this list complete for RC-managed payloads.
/// Runtime calls that hand back an owned `String` the frame must release.
///
/// Two families answer one: a shim the ABI registry declares `Ownership::MintsString`
/// (its Rust signature is `-> *mut c_char`, a fresh allocation), and the
/// carrier accessors below, whose `String` answer is the payload's single
/// reference handed over rather than a new allocation - the carrier never
/// releases one, so the frame that takes the value is the one that gives it
/// back. `unwrap_or` / `unwrap_or_else` retain a fallback that becomes the
/// answer, so both arms answer one owned share.
///
/// Deliberately EXCLUDES `gos_rt_str_concat_drop_a` and the in-place append
/// family, which answer their accumulator itself, and `gos_rt_result_payload`
/// (the payload may already be owned by its binding). A missing entry only
/// leaks; a wrong one double-frees.
fn mints_owned_string(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_result_unwrap_or_str"
            | "gos_rt_result_unwrap_or_node"
            | "gos_rt_option_unwrap"
            | "gos_rt_result_unwrap"
            | "gos_rt_option_default_with"
            | "gos_rt_result_default_with"
    ) || gossamer_abi::mints_owned_string(name)
}

/// Whether `name` answers a fresh `errors::Error` cell whose one share the
/// caller holds.
fn mints_owned_error(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_error_new"
            | "gos_rt_error_from"
            | "gos_rt_error_wrap"
            | "gos_rt_error_with_field"
            | "gos_rt_serde_rd_error"
    )
}

mod answers;
mod channels;
mod copies;
mod field_releases;
pub(crate) mod holder_copies;
mod iterators;
mod json;
pub(super) mod lent_payloads;
mod param_reads;
mod read_counts;
mod region_shares;
mod scope_bound;
pub(super) mod slots;
mod tables;

pub(crate) use answers::*;
pub(crate) use channels::*;
pub(crate) use copies::*;
pub(crate) use field_releases::*;
pub(crate) use holder_copies::*;
pub(crate) use iterators::*;
pub(crate) use json::*;
pub(crate) use lent_payloads::*;
pub(crate) use param_reads::*;
pub(crate) use read_counts::*;
pub(crate) use region_shares::*;
pub(crate) use scope_bound::*;
pub(crate) use slots::*;
pub(crate) use tables::*;

/// Per local, whether it is an enum node the body stops writing before any
/// view of its children exists, so a view taken from it lives as long as a
/// view of a parameter does.
///
/// A seed is a copy of the local, or a child load out of it, into another
/// local. Every statement that can run after a seed - later in its block, or
/// in any block reachable from it - may mention the local only as another
/// seed, a read of its discriminant, or its release in a returning block, and
/// no terminator there may mention it. Writes that build the value before
/// the walk are unrestricted. The local's own release is kept at the return
/// sweep through [`Body::view_roots`].
fn stable_local_roots(body: &Body, tcx: &TyCtxt) -> Vec<bool> {
    let n_locals = body.locals.len();
    let arity = body.arity as usize;
    let seed_source = |stmt: &Statement| -> Option<usize> {
        let StatementKind::Assign { place, rvalue } = &stmt.kind else {
            return None;
        };
        if !place.projection.is_empty() {
            return None;
        }
        let src = match rvalue {
            Rvalue::Use(Operand::Copy(src)) => src,
            Rvalue::CallIntrinsic { name, args }
                if matches!(
                    *name,
                    "gos_enum_load" | "gos_enum_slot_ptr" | "gos_enum_word_addr"
                ) =>
            {
                match args.first() {
                    Some(Operand::Copy(src)) => src,
                    _ => return None,
                }
            }
            _ => return None,
        };
        (src.projection.is_empty() && src.local != place.local).then_some(src.local.0 as usize)
    };
    let mut seeds: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_locals];
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let Some(src) = seed_source(stmt)
                && src > arity
                && src < n_locals
            {
                seeds[src].push((bi, si));
            }
        }
    }
    let successors: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|block| {
            read_counts::block_successors(&block.terminator)
                .into_iter()
                .map(|b| b.as_u32() as usize)
                .collect()
        })
        .collect();
    let mut roots = vec![false; n_locals];
    for (h, sites) in seeds.iter().enumerate() {
        if sites.is_empty() || body.locals[h].region || !tcx.is_counted_node(body.locals[h].ty) {
            continue;
        }
        let local = Local(h as u32);
        // Blocks reachable from a seed's block through its terminator, and
        // the first statement of each seed's own block that runs after it.
        let mut reachable = vec![false; body.blocks.len()];
        let mut queue: Vec<usize> = Vec::new();
        for &(bi, _) in sites {
            queue.extend(successors[bi].iter().copied());
        }
        while let Some(b) = queue.pop() {
            if b < reachable.len() && !reachable[b] {
                reachable[b] = true;
                queue.extend(successors[b].iter().copied());
            }
        }
        let after = |bi: usize, si: usize| {
            reachable[bi] || sites.iter().any(|&(sb, ss)| sb == bi && si > ss)
        };
        let allowed = |block: &BasicBlock, stmt: &Statement| {
            if seed_source(stmt) == Some(h) {
                return true;
            }
            match &stmt.kind {
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, args },
                } => {
                    let on_local = matches!(
                        args.as_slice(),
                        [Operand::Copy(p)] if p.local == local && p.projection.is_empty()
                    );
                    place.local != local
                        && on_local
                        && (*name == "gos_enum_disc_tag"
                            || (*name == "gos_rt_rc_release"
                                && matches!(block.terminator, Terminator::Return)))
                }
                _ => false,
            }
        };
        let stable = body.blocks.iter().enumerate().all(|(bi, block)| {
            let statements_ok = block.stmts.iter().enumerate().all(|(si, stmt)| {
                !after(bi, si)
                    || !crate::opt::stmt_mentions_local(stmt, local)
                    || allowed(block, stmt)
            });
            let terminator_ok = !reachable[bi] && !sites.iter().any(|&(sb, _)| sb == bi)
                || !crate::opt::term_mentions_local(&block.terminator, local);
            statements_ok && terminator_ok
        });
        roots[h] = stable;
    }
    roots
}

/// Whether the views reachable from `root` through `copy_edges` (each
/// `(destination, source)`) contain a cycle: a cursor reassigned from a child
/// loaded out of itself.
fn walks_a_cursor(root: usize, view: &[bool], copy_edges: &[(usize, usize)]) -> bool {
    let mut next: std::collections::HashMap<usize, Vec<usize>> = std::collections::HashMap::new();
    for &(dest, src) in copy_edges {
        if view.get(dest).copied().unwrap_or(false) {
            next.entry(src).or_default().push(dest);
        }
    }
    // Iterative depth-first search; `1` marks a node on the current path.
    let mut state: std::collections::HashMap<usize, u8> = std::collections::HashMap::new();
    let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
    state.insert(root, 1);
    while let Some((node, at)) = stack.pop() {
        let children = next.get(&node).map_or(&[][..], Vec::as_slice);
        if let Some(&child) = children.get(at) {
            stack.push((node, at + 1));
            match state.get(&child) {
                Some(1) => return true,
                Some(_) => {}
                None => {
                    state.insert(child, 1);
                    stack.push((child, 0));
                }
            }
        } else {
            state.insert(node, 2);
        }
    }
    false
}

/// Whether `payload` is read out of a carrier that keeps its own share of it:
/// a parameter, or a carrier copied to or from another binding, whose read is
/// not a move (see `bare_copies`). The carrier still frees the payload, so a
/// new holder needs its own reference.
fn lent_by_kept_carrier(body: &Body, kept: &BareCopies, arity: usize, payload: Local) -> bool {
    body.blocks.iter().flat_map(|b| &b.stmts).any(|stmt| {
        let StatementKind::Assign {
            place,
            rvalue: Rvalue::CallIntrinsic { name, args },
        } = &stmt.kind
        else {
            return false;
        };
        if place.local != payload
            || !place.projection.is_empty()
            || *name != "gos_rt_result_payload"
        {
            return false;
        }
        let Some(Operand::Copy(carrier)) = args.first() else {
            return false;
        };
        let c = carrier.local.0 as usize;
        carrier.projection.is_empty()
            && ((1..=arity).contains(&c)
                || kept.sourced.get(c).copied().unwrap_or(false)
                || kept.target.get(c).copied().unwrap_or(false)
                || kept.extracted_twice.get(c).copied().unwrap_or(false))
    })
}
