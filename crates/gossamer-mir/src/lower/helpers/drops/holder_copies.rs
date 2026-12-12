//! Values of their own for vectors stored into a new holder.

use super::*;
use crate::ir::Projection;

/// Where the value a store hands on came from, following whole-local copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StoredOrigin {
    /// Built, answered, or cloned for this store: nothing else names it.
    Fresh,
    /// A binding of this frame, which the program may still read or write.
    Binding,
    /// Read out of a field, element, or referent of another place.
    Place,
    /// Read out of the environment of the closure this body runs, which
    /// outlives the call.
    Captured,
}

/// The origin of the value `local` holds and every local on the chain of
/// whole-value copies that carried it there, nearest first. A place read
/// ends the chain at the base local of the place it was read from.
pub(super) fn stored_origin(
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
    local: Local,
) -> (StoredOrigin, Vec<Local>, Option<Place>) {
    let arity = body.arity as usize;
    let mut chain = vec![local];
    let mut current = local;
    for _ in 0..body.locals.len() {
        let mut source: Option<Place> = None;
        let mut writes = 0usize;
        for stmt in body.blocks.iter().flat_map(|block| &block.stmts) {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if place.local != current || !place.projection.is_empty() {
                continue;
            }
            if matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0)))) {
                continue;
            }
            writes += 1;
            source = match rvalue {
                Rvalue::Use(Operand::Copy(src)) => Some(src.clone()),
                _ => None,
            };
        }
        let i = current.0 as usize;
        // An element address names a slot of the vector it was read from.
        if writes == 0
            && let Some(vec) = element_address_source(body, current)
        {
            return (StoredOrigin::Place, chain, Some(vec));
        }
        // A capture read names a slot of the closure's environment, which the
        // closure value keeps past this call.
        if writes == 0
            && let Some(env) = capture_read_source(body, current)
        {
            return (StoredOrigin::Captured, chain, Some(env));
        }
        // A reference parameter names the caller's place.
        if (1..=arity).contains(&i) && reference_ty(tcx, body.locals[i].ty) {
            return (StoredOrigin::Place, chain, Some(Place::local(current)));
        }
        // A copy whose vectors were each replaced by a clone of its own holds
        // none of its source's vectors: what a store takes from it is fresh.
        if writes == 1 && source.is_some() && vectors_freshly_cloned(body, tcx, current) {
            return (StoredOrigin::Fresh, chain, None);
        }
        let named = body.locals[i].debug_name.is_some() && i > arity;
        match (writes, source) {
            (1, Some(src)) if !src.projection.is_empty() => {
                return (StoredOrigin::Place, chain, Some(src));
            }
            (1, Some(src)) if (src.local.0 as usize) < body.locals.len() => {
                chain.push(src.local);
                current = src.local;
            }
            _ if named => return (StoredOrigin::Binding, chain, None),
            _ if writes > 1 => return (StoredOrigin::Binding, chain, None),
            _ => return (StoredOrigin::Fresh, chain, None),
        }
    }
    (StoredOrigin::Binding, chain, None)
}

/// Whether every vector field of the aggregate `local` is only ever given a
/// clone of its own (`local.f = gos_rt_vec_clone_field(..)`), the shape a
/// by-value copy of a struct takes, so none is shared with the value copied.
fn vectors_freshly_cloned(body: &Body, tcx: &gossamer_types::TyCtxt, local: Local) -> bool {
    let paths: Vec<Vec<Projection>> =
        crate::lower::aggregate_rc_field_paths(tcx, body.locals[local.0 as usize].ty)
            .into_iter()
            .filter(|(_, kind)| *kind == crate::lower::FieldRcKind::Vec)
            .map(|(path, _)| path.into_iter().map(Projection::Field).collect())
            .collect();
    if paths.is_empty() {
        return false;
    }
    let cloned = |value: Local| {
        body.blocks.iter().any(|block| {
            matches!(&block.terminator, Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                ..
            } if destination.local == value
                && destination.projection.is_empty()
                && matches!(name.as_str(), "gos_rt_vec_clone" | "gos_rt_vec_clone_field"))
        })
    };
    paths.iter().all(|path| {
        let mut stores = body
            .blocks
            .iter()
            .flat_map(|block| &block.stmts)
            .filter_map(|stmt| match &stmt.kind {
                StatementKind::Assign { place, rvalue }
                    if place.local == local && place.projection == *path =>
                {
                    Some(rvalue)
                }
                _ => None,
            })
            .filter(|rvalue| !matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0)))))
            .peekable();
        stores.peek().is_some()
            && stores.all(|rvalue| {
                matches!(rvalue, Rvalue::Use(Operand::Copy(src))
                    if src.projection.is_empty() && cloned(src.local))
            })
    })
}

/// The vector `local` holds an element of, or the address of one, when its one
/// definition is an element read.
fn element_address_source(body: &Body, local: Local) -> Option<Place> {
    let mut source = None;
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
            && destination.local == local
            && destination.projection.is_empty()
        {
            let Some(Operand::Copy(vec)) = args.first() else {
                return None;
            };
            if !matches!(
                name.as_str(),
                "gos_rt_vec_get_ptr"
                    | "gos_rt_vec_get_ptr_unchecked"
                    | "gos_rt_vec_get_i64"
                    | "gos_rt_vec_get_i64_unchecked"
            ) || source.is_some()
            {
                return None;
            }
            source = Some(Place::local(vec.local));
        }
    }
    source
}

/// The environment parameter `local` reads a capture out of, when its one
/// definition is a `gos_load` from a parameter.
fn capture_read_source(body: &Body, local: Local) -> Option<Place> {
    let mut source = None;
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
            && destination.local == local
            && destination.projection.is_empty()
        {
            let Some(Operand::Copy(env)) = args.first() else {
                return None;
            };
            if name != "gos_load"
                || !env.projection.is_empty()
                || !(1..=body.arity as usize).contains(&(env.local.0 as usize))
                || source.is_some()
            {
                return None;
            }
            source = Some(Place::local(env.local));
        }
    }
    source
}

/// Whether `local` is a closure environment: allocated under a closure's
/// child layout.
fn is_closure_env(body: &Body, local: Local) -> bool {
    body.blocks.iter().flat_map(|b| &b.stmts).any(|stmt| {
        matches!(&stmt.kind, StatementKind::Assign {
            place,
            rvalue: Rvalue::CallIntrinsic { name: "gos_rc_alloc", args },
        } if place.projection.is_empty()
            && place.local == local
            && matches!(args.get(1), Some(Operand::Const(ConstValue::Str(meta)))
                if meta.starts_with("gos_rc_meta_closure_")))
    })
}

fn reference_ty(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> bool {
    matches!(tcx.kind_of(ty), gossamer_types::TyKind::Ref { .. })
}

/// Whether `local` is mentioned anywhere other than by a reference-count
/// helper.
fn operand_mentions(op: &Operand, local: Local) -> bool {
    matches!(op, Operand::Copy(p) if p.local == local
        || p.projection.iter().any(|step| matches!(step, Projection::Index(l) if *l == local)))
}

fn is_count_helper(name: &str) -> bool {
    name.ends_with("_retain")
        || name.ends_with("_release")
        || name.ends_with("_free")
        || name.contains("_retain_")
        || name.contains("_release_")
        || name.contains("_free_")
}

fn stmt_reads(stmt: &Statement, local: Local) -> bool {
    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
        return false;
    };
    if place.local == local && !place.projection.is_empty() {
        return true;
    }
    if place
        .projection
        .iter()
        .any(|step| matches!(step, Projection::Index(l) if *l == local))
    {
        return true;
    }
    let m = |op: &Operand| operand_mentions(op, local);
    match rvalue {
        Rvalue::CallIntrinsic { name, args } => !is_count_helper(name) && args.iter().any(m),
        Rvalue::Use(op)
        | Rvalue::UnaryOp { operand: op, .. }
        | Rvalue::Cast { operand: op, .. } => m(op),
        Rvalue::BinaryOp { lhs, rhs, .. } => m(lhs) || m(rhs),
        Rvalue::Aggregate { operands, .. } => operands.iter().any(m),
        Rvalue::Repeat { value, .. } => m(value),
        Rvalue::Ref { place: p, .. } | Rvalue::Len(p) => p.local == local,
        Rvalue::StaticLoad(_) => false,
    }
}

fn stmt_redefines(stmt: &Statement, local: Local) -> bool {
    matches!(&stmt.kind, StatementKind::Assign { place, rvalue }
        if place.local == local
            && place.projection.is_empty()
            && !matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0)))))
}

fn terminator_reads(terminator: &Terminator, local: Local) -> bool {
    let m = |op: &Operand| operand_mentions(op, local);
    match terminator {
        Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } => !is_count_helper(name) && args.iter().any(m),
        Terminator::Call { args, callee, .. } => args.iter().any(m) || m(callee),
        Terminator::SwitchInt { discriminant, .. } => m(discriminant),
        _ => false,
    }
}

fn terminator_redefines(terminator: &Terminator, local: Local) -> bool {
    matches!(terminator, Terminator::Call { destination, .. }
        if destination.local == local && destination.projection.is_empty())
}

/// Whether some path from just past statement `stmt` of `block` reads
/// `local` before giving it a whole new value. A loop back into `block`
/// rescans it from its first statement.
pub(super) fn read_after(body: &Body, local: Local, block: usize, stmt: usize) -> bool {
    let scan = |bi: usize, from: usize| -> Option<bool> {
        let b = &body.blocks[bi];
        for s in b.stmts.iter().skip(from) {
            if stmt_reads(s, local) {
                return Some(true);
            }
            if stmt_redefines(s, local) {
                return Some(false);
            }
        }
        if terminator_reads(&b.terminator, local) {
            return Some(true);
        }
        if terminator_redefines(&b.terminator, local) {
            return Some(false);
        }
        None
    };
    // A store the terminator makes is followed by the block's successors
    // only; the terminator itself is the store.
    if stmt < body.blocks[block].stmts.len()
        && let Some(read) = scan(block, stmt + 1)
    {
        return read;
    }
    let mut seen = vec![false; body.blocks.len()];
    let mut queue: Vec<usize> = block_successors(&body.blocks[block].terminator)
        .into_iter()
        .map(|b| b.as_u32() as usize)
        .collect();
    while let Some(bi) = queue.pop() {
        if bi >= seen.len() || std::mem::replace(&mut seen[bi], true) {
            continue;
        }
        match scan(bi, 0) {
            Some(true) => return true,
            Some(false) => {}
            None => queue.extend(
                block_successors(&body.blocks[bi].terminator)
                    .into_iter()
                    .map(|b| b.as_u32() as usize),
            ),
        }
    }
    false
}

/// Whether the value a store at `(block, stmt)` hands on is still observable
/// through where it came from once the store has run. `ret` marks a copy
/// into the return slot, past which this frame's own values are dead.
pub(super) fn source_outlives_store(
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
    value: Local,
    (block, stmt): (usize, usize),
    ret: bool,
) -> bool {
    let (origin, chain, place) = stored_origin(body, tcx, value);
    let chain_read = || chain.iter().any(|l| read_after(body, *l, block, stmt));
    match origin {
        // A value built for the store that the frame still reads afterwards
        // is named after all: a call result taken straight into a binding.
        StoredOrigin::Fresh | StoredOrigin::Binding => !ret && chain_read(),
        StoredOrigin::Captured => true,
        StoredOrigin::Place => {
            let Some(place) = place else { return true };
            // A referent belongs to the caller, which outlives this frame.
            let through_reference = place
                .projection
                .iter()
                .any(|s| matches!(s, Projection::Deref))
                || reference_ty(tcx, body.locals[place.local.0 as usize].ty);
            // A vector parameter is the caller's value, lent for the call, so an
            // element read out of it is the caller's too.
            let parameter = place.projection.is_empty()
                && (1..=body.arity as usize).contains(&(place.local.0 as usize));
            if through_reference || parameter || container_belongs_elsewhere(body, tcx, &place) {
                return true;
            }
            !ret && (chain_read() || read_after(body, place.local, block, stmt))
        }
    }
}

/// Whether `place`, a vector a stored element was read out of, is a local
/// holding a vector something outside the frame keeps: one copied out of a
/// referent's or a parameter's field, or out of a closure's capture. The
/// element is that owner's, and outlives every use the frame makes of the
/// local.
fn container_belongs_elsewhere(body: &Body, tcx: &gossamer_types::TyCtxt, place: &Place) -> bool {
    if !place.projection.is_empty() || (1..=body.arity as usize).contains(&(place.local.0 as usize))
    {
        return false;
    }
    match stored_origin(body, tcx, place.local) {
        (StoredOrigin::Captured, ..) => true,
        // A closure may answer storage its environment keeps (a field getter
        // answers a copy-on-write clone of the field), so its answer's elements
        // are that environment's too.
        // A vector copy shares its elements with the vector it copied, and a
        // `MutexCell`'s boxed value is a share of the cell's own box, so the
        // elements of either belong to the storage that keeps them.
        (StoredOrigin::Fresh, chain, _) => chain.last().is_some_and(|origin| {
            answered_by_closure_value(body, *origin) || answered_by_vector_copy(body, *origin)
        }),
        (StoredOrigin::Binding, chain, _) => chain
            .last()
            .is_some_and(|origin| answered_by_vector_copy(body, *origin)),
        (StoredOrigin::Place, _, Some(source)) => {
            source
                .projection
                .iter()
                .any(|s| matches!(s, Projection::Deref))
                || reference_ty(tcx, body.locals[source.local.0 as usize].ty)
                || (1..=body.arity as usize).contains(&(source.local.0 as usize))
        }
        _ => false,
    }
}

/// Whether `local` is defined by a copy of a vector, which shares its buffer
/// and so its elements with the vector copied, or by a share of a
/// `MutexCell`'s boxed value, whose elements the cell keeps.
fn answered_by_vector_copy(body: &Body, local: Local) -> bool {
    body.blocks.iter().any(|block| {
        matches!(&block.terminator, Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } if destination.local == local
            && destination.projection.is_empty()
            && matches!(
                name.as_str(),
                "gos_rt_vec_clone"
                    | "gos_rt_vec_clone_field"
                    | "gos_rt_mutex_cell_box_get"
                    | "gos_rt_mutex_cell_box_lock"
            ))
    })
}

/// Whether `local` is defined by a call through a closure value.
fn answered_by_closure_value(body: &Body, local: Local) -> bool {
    body.blocks.iter().any(|block| {
        matches!(&block.terminator, Terminator::Call {
            callee: Operand::Copy(_),
            destination,
            ..
        } if destination.local == local && destination.projection.is_empty())
    })
}

/// Which stores a statement makes of a whole local, as operand positions.
#[derive(Clone, Copy)]
enum StoreSite {
    /// Operand `index` of an aggregate.
    Aggregate(usize),
    /// Argument `index` of an intrinsic call that keeps it.
    Intrinsic(usize),
    /// The right-hand side of a field or element store.
    FieldStore,
    /// The value copied into the return slot.
    Return,
    /// The value argument `index` of a call storing into a container.
    ContainerStore(usize),
}

/// The type at `path` inside the aggregate `ty`.
pub(super) fn field_ty_at(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
    path: &[u32],
) -> Option<gossamer_types::Ty> {
    use gossamer_types::TyKind;
    let mut ty = ty;
    for &index in path {
        ty = match tcx.kind_of(ty) {
            TyKind::Adt { def, substs } => {
                let fields = if substs.is_empty() {
                    tcx.struct_field_tys(*def)?.to_vec()
                } else {
                    tcx.struct_fields_instance(*def, substs)
                        .map(<[gossamer_types::Ty]>::to_vec)
                        .or_else(|| {
                            tcx.adt_field_tys(*def, substs)
                                .map(<[gossamer_types::Ty]>::to_vec)
                        })?
                };
                *fields.get(index as usize)?
            }
            TyKind::Tuple(elems) => *elems.get(index as usize)?,
            TyKind::Array { elem, len } if (index as usize) < len.to_usize() => *elem,
            _ => return None,
        };
    }
    Some(ty)
}

/// How a stored value of type `ty` gets storage of its own: one vector
/// clone, a clone per vector field of an aggregate, or nothing when it holds
/// no vector.
enum CopyShape {
    Vector(gossamer_types::Ty),
    /// A table, copied whole by its clone helper.
    Table(gossamer_types::Ty, &'static str),
    Fields(gossamer_types::Ty, Vec<(Vec<u32>, gossamer_types::Ty)>),
}

/// The clone helper for a table of type `ty`, or `None` for anything else.
fn table_clone_symbol(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<&'static str> {
    if matches!(tcx.kind_of(ty), gossamer_types::TyKind::HashMap { .. }) {
        return Some("gos_rt_map_clone");
    }
    match handle_container(tcx, ty)? {
        HandleContainer::Set => Some("gos_rt_set_clone"),
        HandleContainer::Deque => Some("gos_rt_deque_clone"),
        HandleContainer::Heap => Some("gos_rt_vec_clone"),
    }
}

fn copy_shape(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> Option<CopyShape> {
    use gossamer_types::TyKind;
    // A `&mut Vec` crosses as the vector's handle, so a store of one through
    // its reference copies the vector it names.
    let mut peeled = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(peeled) {
        peeled = *inner;
    }
    if peeled == ty
        && let Some(symbol) = table_clone_symbol(tcx, ty)
    {
        return Some(CopyShape::Table(ty, symbol));
    }
    match tcx.kind_of(peeled) {
        TyKind::Vec(_) | TyKind::Slice(_) => Some(CopyShape::Vector(peeled)),
        TyKind::Adt { .. } | TyKind::Tuple(_) | TyKind::Array { .. } if peeled == ty => {
            let fields: Vec<(Vec<u32>, gossamer_types::Ty)> = aggregate_rc_field_paths(tcx, ty)
                .into_iter()
                // A table field takes its own copy from the aggregate-copy
                // retains, which clone it into the new storage.
                .filter_map(|(path, kind)| {
                    if kind != FieldRcKind::Vec {
                        return None;
                    }
                    let field = field_ty_at(tcx, ty, &path)?;
                    matches!(tcx.kind_of(field), TyKind::Vec(_) | TyKind::Slice(_))
                        .then_some((path, field))
                })
                .collect();
            (!fields.is_empty()).then_some(CopyShape::Fields(ty, fields))
        }
        _ => None,
    }
}

/// The table copy a store at `(block, stmt)` owes when the stored local's MIR
/// type is the handle word a set, deque, or heap constructor gives it: the
/// slot it lands in, an `Option` / `Result` payload or an aggregate operand,
/// names the table type.
fn slot_table_shape(
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
    block: usize,
    stmt: usize,
    site: StoreSite,
) -> Option<CopyShape> {
    use gossamer_types::TyKind;
    let StatementKind::Assign { place, rvalue } = &body.blocks[block].stmts.get(stmt)?.kind else {
        return None;
    };
    if !place.projection.is_empty() {
        return None;
    }
    let holder = body.locals[place.local.0 as usize].ty;
    let slot = match (site, rvalue) {
        (StoreSite::Intrinsic(1), Rvalue::CallIntrinsic { name, .. })
            if matches!(*name, "gos_rt_result_new" | "gos_rt_result_new_owned") =>
        {
            match tcx.kind_of(holder) {
                TyKind::Adt { substs, .. } => *substs.types().first()?,
                _ => return None,
            }
        }
        (StoreSite::Aggregate(k), Rvalue::Aggregate { .. }) => {
            field_ty_at(tcx, holder, &[u32::try_from(k).ok()?])?
        }
        _ => return None,
    };
    let symbol = table_clone_symbol(tcx, slot)?;
    Some(CopyShape::Table(slot, symbol))
}

fn container_store_value(name: &str, args: &[Operand]) -> Option<usize> {
    if name == "gos_rt_vec_set_slots" {
        return (args.len() >= 2).then(|| args.len() - 1);
    }
    super::param_reads::stored_value_index(name, args)
}

fn new_local(body: &mut Body, ty: gossamer_types::Ty) -> Local {
    let local = Local(u32::try_from(body.locals.len()).expect("local overflow"));
    body.locals.push(crate::ir::LocalDecl {
        ty,
        debug_name: None,
        mutable: false,
        region: false,
    });
    local
}

fn new_block(body: &mut Body, span: gossamer_lex::Span) -> usize {
    let index = body.blocks.len();
    body.blocks.push(crate::ir::BasicBlock {
        id: BlockId(u32::try_from(index).expect("block overflow")),
        stmts: Vec::new(),
        terminator: Terminator::Return,
        span,
        terminator_span: None,
        terminator_inlined: None,
    });
    index
}

/// Gives a vector, or an aggregate holding one, stored into a new holder - a
/// tuple, struct, or enum being built, an `Option` or `Result`, a container, a
/// field, or the return slot - storage of its own when the place it came from
/// can still read or write it afterwards.
///
/// A vector's storage is shared by count and written in place, so a holder
/// and a binding naming one buffer would each see the other's writes. A value
/// nothing names after the store is handed over as it is.
pub(crate) fn copy_values_into_holders(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let n_locals = body.locals.len();
    let bare = |op: &Operand| match op {
        Operand::Copy(p) if p.projection.is_empty() && (p.local.0 as usize) < n_locals => {
            Some(p.local)
        }
        _ => None,
    };
    let mut sites: Vec<(usize, usize, StoreSite, Local, bool)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            match rvalue {
                Rvalue::Aggregate { operands, .. } => {
                    // A lent comparison slot reads the value where it lies.
                    if place.projection.is_empty() && body.lent_slots.contains(&place.local) {
                        continue;
                    }
                    for (k, op) in operands.iter().enumerate() {
                        // An operand the literal shares with a binding nothing
                        // writes, in a value only read, keeps that storage.
                        if place.projection.is_empty()
                            && body.shared_stores.contains(&(place.local, k))
                        {
                            continue;
                        }
                        if let Some(l) = bare(op) {
                            // A local the literal stores again in a later
                            // operand is read past this store: only its last
                            // store may take the value over.
                            let stored_again =
                                operands[k + 1..].iter().any(|later| bare(later) == Some(l));
                            sites.push((bi, si, StoreSite::Aggregate(k), l, stored_again));
                        }
                    }
                }
                Rvalue::CallIntrinsic { name, args } => {
                    let index = match *name {
                        "gos_rt_result_new" | "gos_rt_result_new_owned" => 1,
                        "gos_store" | "gos_rt_enum_box_aggr" => 2,
                        _ => continue,
                    };
                    // A closure names its captures rather than copying them:
                    // its writes reach the binding it captured.
                    if *name == "gos_store"
                        && matches!(args.first(), Some(Operand::Copy(env)) if env.projection.is_empty()
                            && is_closure_env(body, env.local))
                    {
                        continue;
                    }
                    if let Some(l) = args.get(index).and_then(bare) {
                        sites.push((bi, si, StoreSite::Intrinsic(index), l, false));
                    }
                }
                Rvalue::Use(op) => {
                    let Some(l) = bare(op) else { continue };
                    if place.local == Local::RETURN && place.projection.is_empty() {
                        sites.push((bi, si, StoreSite::Return, l, false));
                    } else if !place.projection.is_empty() {
                        sites.push((bi, si, StoreSite::FieldStore, l, false));
                    }
                }
                _ => {}
            }
        }
        // A container store of a vector is `copy_stored_containers`' to copy;
        // an aggregate holding one is this pass's.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &block.terminator
            && let Some(index) = container_store_value(name, args)
            && let Some(l) = args.get(index).and_then(bare)
            && matches!(
                copy_shape(tcx, body.locals[l.0 as usize].ty),
                Some(CopyShape::Fields(..))
            )
        {
            sites.push((
                bi,
                block.stmts.len(),
                StoreSite::ContainerStore(index),
                l,
                false,
            ));
        }
    }
    let mut copies: Vec<(usize, usize, StoreSite, Local, CopyShape)> = Vec::new();
    for (bi, si, site, value, stored_again) in sites {
        let Some(shape) = copy_shape(tcx, body.locals[value.0 as usize].ty)
            .or_else(|| slot_table_shape(body, tcx, bi, si, site))
        else {
            continue;
        };

        let ret = matches!(site, StoreSite::Return);
        if stored_again || source_outlives_store(body, tcx, value, (bi, si), ret) {
            copies.push((bi, si, site, value, shape));
        }
    }
    // Later sites first, so splitting a block keeps earlier indices valid.
    // Two operands of one statement share its position, and the first split
    // moves that statement into a block of its own; each split is recorded as
    // `(block, first moved index, new block)` so a later site follows it.
    copies.sort_by_key(|&(bi, si, ..)| std::cmp::Reverse((bi, si)));
    let mut relocations: Vec<(usize, usize, usize)> = Vec::new();
    for (bi, si, site, value, shape) in copies {
        let (bi, si) = relocations
            .iter()
            .fold((bi, si), |(b, s), &(from, start, to)| {
                if b == from && s >= start {
                    (to, s - start)
                } else {
                    (b, s)
                }
            });
        let span = body.blocks[bi].span;
        let copy_ty = match &shape {
            CopyShape::Vector(ty) | CopyShape::Table(ty, _) | CopyShape::Fields(ty, _) => *ty,
        };
        let copy = new_local(body, copy_ty);
        // A copy made inside an arena region lives in that region too.
        let in_region = body.locals[value.0 as usize].region;
        body.locals[copy.0 as usize].region = in_region;
        // An enum node takes its share of a vector payload by a retain the
        // constructor places just before the store, which the copy then takes
        // instead.
        let node_retain = if matches!(site, StoreSite::Intrinsic(2)) {
            (0..si).rev().find(|&r| {
                matches!(&body.blocks[bi].stmts[r].kind, StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name: "gos_rt_vec_retain", args }, ..
                } if matches!(args.as_slice(), [Operand::Copy(p)] if *p == Place::local(value)))
            })
        } else {
            None
        };
        let split = node_retain.unwrap_or(si);
        let rest = new_block(body, span);
        relocations.push((bi, split, rest));
        let rest_stmts = body.blocks[bi].stmts.split_off(split);
        let terminator = std::mem::replace(&mut body.blocks[bi].terminator, Terminator::Return);
        body.blocks[rest].stmts = rest_stmts;
        body.blocks[rest].terminator = terminator;
        body.blocks[rest].terminator_span = body.blocks[bi].terminator_span;
        let inlined = body.blocks[bi].terminator_inlined.clone();
        body.blocks[rest].terminator_inlined = inlined;
        let with_copy = Operand::Copy(Place::local(copy));
        if node_retain.is_some()
            && let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { args, .. },
                ..
            } = &mut body.blocks[rest].stmts[0].kind
        {
            args[0] = with_copy.clone();
        }
        match site {
            StoreSite::ContainerStore(k) => {
                if let Terminator::Call { args, .. } = &mut body.blocks[rest].terminator {
                    args[k] = with_copy.clone();
                }
            }
            _ => {
                if let StatementKind::Assign { rvalue, .. } =
                    &mut body.blocks[rest].stmts[si - split].kind
                {
                    let operand = match (site, rvalue) {
                        (StoreSite::Aggregate(k), Rvalue::Aggregate { operands, .. }) => {
                            operands.get_mut(k)
                        }
                        (StoreSite::Intrinsic(k), Rvalue::CallIntrinsic { args, .. }) => {
                            args.get_mut(k)
                        }
                        (StoreSite::FieldStore | StoreSite::Return, Rvalue::Use(op)) => Some(op),
                        _ => None,
                    };
                    if let Some(op) = operand {
                        *op = with_copy.clone();
                    }
                }
            }
        }
        let clone_call = |source: Place, destination: Place, target: usize| Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_vec_clone".to_string())),
            args: vec![Operand::Copy(source)],
            destination,
            target: Some(BlockId(u32::try_from(target).expect("block overflow"))),
        };
        match shape {
            CopyShape::Vector(_) => {
                body.blocks[bi].terminator =
                    clone_call(Place::local(value), Place::local(copy), rest);
            }
            CopyShape::Table(_, symbol) => {
                body.blocks[bi].terminator = Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(symbol.to_string())),
                    args: vec![Operand::Copy(Place::local(value))],
                    destination: Place::local(copy),
                    target: Some(BlockId(u32::try_from(rest).expect("block overflow"))),
                };
            }
            CopyShape::Fields(_, fields) => {
                // The aggregate's words first, then each vector field swapped for
                // a clone of its own.
                body.blocks[bi].stmts.push(Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(copy),
                        rvalue: Rvalue::Use(Operand::Copy(Place::local(value))),
                    },
                    span,
                    inlined: None,
                });
                let mut at = bi;
                for (path, field_ty) in fields {
                    let field = Place {
                        local: copy,
                        projection: path
                            .iter()
                            .map(|i| Projection::Field(*i))
                            .collect::<Vec<_>>()
                            .into(),
                    };
                    let cloned = new_local(body, field_ty);
                    body.locals[cloned.0 as usize].region = in_region;
                    let next = new_block(body, span);
                    body.blocks[at].terminator =
                        clone_call(field.clone(), Place::local(cloned), next);
                    body.blocks[next].stmts.push(Statement {
                        kind: StatementKind::Assign {
                            place: field,
                            rvalue: Rvalue::Use(Operand::Copy(Place::local(cloned))),
                        },
                        span,
                        inlined: None,
                    });
                    at = next;
                }
                body.blocks[at].terminator = Terminator::Goto {
                    target: BlockId(u32::try_from(rest).expect("block overflow")),
                };
            }
        }
    }
}
