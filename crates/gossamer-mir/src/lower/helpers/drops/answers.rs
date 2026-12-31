//! Values a body answers or discards, and the shares they carry.

use super::*;

/// True when nothing looks at what a call answered.
///
/// A `let _ = m.insert(..)` binds the answer to a name no one reads, so the
/// destination's only reader is that copy. Following the one hop keeps the
/// discarded-answer form the same whether the call site names the answer or
/// not.
pub(super) fn answer_is_discarded(
    body: &Body,
    reads: &std::collections::HashMap<u32, usize>,
    dest: Local,
) -> bool {
    if reads.get(&dest.0).copied().unwrap_or(0) == 0 {
        return true;
    }
    let mut hop: Option<Local> = None;
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            let Rvalue::Use(Operand::Copy(src)) = rvalue else {
                continue;
            };
            if src.projection.is_empty() && src.local == dest {
                if !place.projection.is_empty() || hop.is_some() {
                    return false;
                }
                hop = Some(place.local);
            }
        }
    }
    // Any other shape of read - an argument, an operand - looks at the answer.
    let copied_out = usize::from(hop.is_some());
    if reads.get(&dest.0).copied().unwrap_or(0) != copied_out {
        return false;
    }
    hop.is_some_and(|h| reads.get(&h.0).copied().unwrap_or(0) == 0)
}
/// Keyed containers that read a `String` key's text without keeping the
/// pointer it was handed.
///
/// The frame stays the key's only owner, so it reclaims the key per site
/// rather than only at the return - which is what a map probed in a loop
/// needs. A consuming call (an insert) takes the argument's share and gives
/// it back itself, so the frame has nothing left to release there.
pub(super) fn copies_string_key(name: &str) -> bool {
    (name.starts_with("gos_rt_map_") || name.starts_with("gos_rt_set_"))
        && (name.contains("_str") || name.contains("_skey"))
        && !is_consuming_call(name)
}

/// Releases a `String` a keyed container read and nothing else names.
///
/// A key built at the call site - `m.get(format("k{i}"))` - is a temporary the
/// frame owns: the container reads the text, not the pointer, so the string
/// has no other holder once the call returns. Only a key bound to a name
/// reaches the binding's own release, so an unbound one is reclaimed here, at
/// the call that read it.
///
/// The condition is deliberately narrow: the operand must be a bare local of
/// `String` type, read exactly once in the whole body (this argument), and
/// written by an owning call rather than borrowed from another holder.
pub(crate) fn insert_copied_key_releases(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    use gossamer_types::TyKind;
    if body.locals.is_empty() {
        return;
    }
    let reads = collect_local_read_counts(body);
    let mut written_by_call = vec![false; body.locals.len()];
    let mut written_otherwise = vec![false; body.locals.len()];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, .. } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < written_otherwise.len()
            {
                written_otherwise[place.local.0 as usize] = true;
            }
        }
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < written_by_call.len()
        {
            let owned = match callee {
                Operand::FnRef { .. } => true,
                Operand::Const(ConstValue::Str(name)) => mints_owned_string(name),
                _ => false,
            };
            // Slot reads keep the pointee's share with its existing holder.
            if owned {
                written_by_call[destination.local.0 as usize] = true;
            } else {
                written_otherwise[destination.local.0 as usize] = true;
            }
        }
    }
    let mut sites: Vec<(usize, Local)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            target: Some(_),
            ..
        } = &block.terminator
        else {
            continue;
        };
        if !copies_string_key(name) {
            continue;
        }
        for arg in args.iter().skip(1) {
            let Operand::Copy(p) = arg else { continue };
            if !p.projection.is_empty() {
                continue;
            }
            let idx = p.local.0 as usize;
            if idx >= body.locals.len()
                || body.locals[idx].region
                || !matches!(tcx.kind_of(body.locals[idx].ty), TyKind::String)
                || !written_by_call[idx]
                || written_otherwise[idx]
                || reads.get(&p.local.0).copied().unwrap_or(0) != 1
            {
                continue;
            }
            sites.push((bi, p.local));
        }
    }
    if sites.is_empty() {
        return;
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for (bi, local) in sites {
        let Terminator::Call {
            target: Some(t), ..
        } = body.blocks[bi].terminator
        else {
            continue;
        };
        let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let span = body.blocks[t.0 as usize].span;
        body.blocks[t.0 as usize].stmts.insert(
            0,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(dest),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_str_free_typed",
                        args: vec![Operand::Copy(Place::local(local))],
                    },
                },
                span,
                inlined: None,
            },
        );
    }
}

/// Whether statement `si` of `block` is the at-return sweep's release of
/// `local`: the last release of it in a returning block.
fn is_return_sweep_release(
    block: &BasicBlock,
    si: usize,
    local: Local,
    accounting: &impl Fn(&str) -> bool,
) -> bool {
    matches!(block.terminator, Terminator::Return)
        && !block.stmts[si + 1..].iter().any(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if accounting(name)
                    && matches!(args.first(), Some(Operand::Copy(p)) if p.local == local && p.projection.is_empty())
            )
        })
}

/// A block's mentions of one local: its last statement doing so, and whether
/// its terminator does.
#[derive(Clone, Copy)]
struct BlockMention {
    block: usize,
    last_stmt: Option<usize>,
    term: bool,
    /// The block's first mention gives the local a new value without reading
    /// the old one, so the old value is dead on entry to it.
    rebinds_first: bool,
}

/// The locals statement `si` of `block` gives a new value without reading
/// the one they hold: a whole assignment whose value does not mention the
/// local, or a release of the local that the block's next mention of it
/// overwrites (the release that precedes a rebinding, which reads only a
/// value an earlier release has already given up and cleared).
fn rebinds_at(block: &BasicBlock, si: usize, accounting: &impl Fn(&str) -> bool) -> Option<Local> {
    let StatementKind::Assign { place, rvalue } = &block.stmts[si].kind else {
        return None;
    };
    if let Rvalue::CallIntrinsic { name, args } = rvalue
        && accounting(name)
        && let Some(Operand::Copy(p)) = args.first()
        && p.projection.is_empty()
    {
        let local = p.local;
        let next = block.stmts[si + 1..]
            .iter()
            .find(|stmt| crate::opt::stmt_mentions_local(stmt, local))?;
        return matches!(&next.kind, StatementKind::Assign { place, rvalue }
            if place.local == local
                && place.projection.is_empty()
                && !crate::opt::rvalue_mentions_local(rvalue, local))
        .then_some(local);
    }
    (place.projection.is_empty()
        && !matches!(rvalue, Rvalue::Use(Operand::Const(_)))
        && !crate::opt::rvalue_mentions_local(rvalue, place.local))
    .then_some(place.local)
}

/// Whether statement `si` of `block` moves `local` (or its `field`) whole into
/// another local: a copy that the next mention of `local` follows by clearing
/// the place it read. The local holds nothing after the move, so its value is
/// the receiver's to give back.
fn moved_out_at(block: &BasicBlock, si: usize, local: Local, field: Option<u32>) -> bool {
    let held = Place {
        local,
        projection: field
            .map(|field| vec![crate::ir::Projection::Field(field)])
            .unwrap_or_default(),
    };
    let StatementKind::Assign {
        place,
        rvalue: Rvalue::Use(Operand::Copy(source)),
    } = &block.stmts[si].kind
    else {
        return false;
    };
    if *source != held || place.local == local {
        return false;
    }
    block.stmts[si + 1..]
        .iter()
        .find(|stmt| crate::opt::stmt_mentions_local(stmt, local))
        .is_some_and(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                } if *place == held)
        })
}

/// `(source, alias)` for each local copied, whole or through its fields, built
/// into an aggregate, or referred to, by another local that is never released:
/// the alias holds no reference of its own (a lent method receiver, a peeked
/// binding, the vector read out of a borrowed box, a struct peeked whole), so a
/// read of it is a read of the source, and the source's release must follow it.
fn borrowed_aliases(body: &Body) -> Vec<(Local, Local)> {
    let n = body.locals.len();
    let mut released = vec![false; n];
    let mut releases_fields = vec![false; n];
    let mut note = |name: &str, args: &[Operand]| {
        if crate::uniqueness::is_release_intrinsic(name)
            && let Some(Operand::Copy(p)) = args.first()
        {
            let flags = if p.projection.is_empty() {
                &mut released
            } else {
                &mut releases_fields
            };
            if let Some(flag) = flags.get_mut(p.local.0 as usize) {
                *flag = true;
            }
        }
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &stmt.kind
            {
                note(name, args);
            }
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &block.terminator
        {
            note(name, args);
        }
    }
    let fields_only = |p: &Place| {
        p.projection
            .iter()
            .all(|step| matches!(step, crate::ir::Projection::Field(_)))
    };
    let mut pairs = Vec::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            let alias = place.local.0 as usize;
            if !place.projection.is_empty()
                || place.local == Local::RETURN
                || alias >= n
                || released[alias]
            {
                continue;
            }
            let sources: Vec<Local> = match rvalue {
                Rvalue::Use(Operand::Copy(src)) if fields_only(src) => vec![src.local],
                Rvalue::Ref { place: src, .. } if fields_only(src) => vec![src.local],
                Rvalue::Aggregate { operands, .. } if !releases_fields[alias] => operands
                    .iter()
                    .filter_map(|op| match op {
                        Operand::Copy(src) if fields_only(src) => Some(src.local),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            for src in sources {
                if src != place.local
                    && (src.0 as usize) < n
                    && !pairs.contains(&(src, place.local))
                {
                    pairs.push((src, place.local));
                }
            }
        }
    }
    pairs
}

pub(crate) fn insert_early_releases(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    // Locals a payload read lends out of: the read borrows the value's
    // children, and that borrow's lifetime is invisible to the mention
    // analysis, so these locals' releases stay at the return sweep (see the
    // candidate match below).
    // So are the roots other locals view the children of.
    let lenders = payload_lenders(body);
    let aliases = borrowed_aliases(body);
    let lends = |local: Local| {
        lenders.get(local.0 as usize).copied().unwrap_or(false) || body.view_roots.contains(&local)
    };

    let n_locals = body.locals.len();
    let n_blocks = body.blocks.len();
    if n_locals == 0 || n_blocks == 0 {
        return;
    }
    // Sequences an element is read out of: the reader takes its share of the
    // element after the read, so the sequence gives its elements back no
    // sooner than its block's end.
    let mut elements_read = vec![false; n_locals];
    {
        let mut mark = |name: &str, args: &[Operand]| {
            if (name.starts_with("gos_rt_vec_get") || super::answers_borrowed_element(name))
                && let Some(Operand::Copy(p)) = args.first()
                && p.projection.is_empty()
                && let Some(flag) = elements_read.get_mut(p.local.0 as usize)
            {
                *flag = true;
            }
        };
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } = &stmt.kind
                {
                    mark(name, args);
                }
            }
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } = &block.terminator
            {
                mark(name, args);
            }
        }
    }

    // RELEASE-side accounting only. A retain READS its argument (it
    // hands a fresh share to a holder that was just initialised from
    // this local), so retains MUST count as mentions: inserting the
    // early release+null between a store and its follow-up retain made
    // the retain see null - the new holder never got its share and the
    // node freed while still referenced.
    let accounting = |name: &str| -> bool {
        matches!(
            name,
            "gos_rt_rc_release"
                | "gos_rt_rc_weak_release"
                | "gos_rt_aggr_release_children"
                | "gos_rt_aggr_zero_guarded"
                | "gos_rt_option_slot_release"
                | "gos_rt_vec_free"
        )
    };

    // Candidates: (local, release-intrinsic, optional meta symbol),
    // harvested from release calls sitting in Return blocks.
    let mut candidates: Vec<ReleaseCandidate> = Vec::new();
    let mut seen: std::collections::HashSet<(u32, Option<u32>)> = std::collections::HashSet::new();
    for block in &body.blocks {
        if !matches!(block.terminator, Terminator::Return) {
            continue;
        }
        for stmt in &block.stmts {
            let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &stmt.kind
            else {
                continue;
            };
            let Some(Operand::Copy(p)) = args.first() else {
                continue;
            };
            // A channel end held in a tuple field (the pair `channel()`
            // answers, before it is destructured) is released with the
            // field, so the end's last release is not held to the return.
            if let [crate::ir::Projection::Field(field)] = p.projection.as_slice()
                && *name == "gos_rt_rc_release"
                && !lends(p.local)
                && channel_end_field(tcx, body.locals[p.local.0 as usize].ty, *field)
            {
                if seen.insert((p.local.0, Some(*field))) {
                    candidates.push((p.local, "gos_rt_rc_release", None, Some(*field)));
                }
                continue;
            }
            // A field of a value whose release runs a cleanup is given back
            // at the holder's last use, so the cleanup runs at the cleanup
            // point that follows rather than when the frame returns.
            if let [crate::ir::Projection::Field(field)] = p.projection.as_slice()
                && matches!(*name, "gos_rt_rc_release" | "gos_rt_vec_free")
                && !lends(p.local)
                && tcx.is_scope_bound(body.locals[p.local.0 as usize].ty)
            {
                if seen.insert((p.local.0, Some(*field))) {
                    let release = if *name == "gos_rt_rc_release" {
                        "gos_rt_rc_release"
                    } else {
                        "gos_rt_vec_free"
                    };
                    candidates.push((p.local, release, None, Some(*field)));
                }
                continue;
            }
            if !p.projection.is_empty() {
                continue;
            }
            let release: &'static str = match *name {
                // An enum box whose payload was loaded somewhere in the
                // body keeps its at-return release: the load result
                // borrows the box's children (string / vec payloads freed
                // at box teardown), and an early release would free them
                // under the borrower.
                "gos_rt_rc_release" if !lends(p.local) => "gos_rt_rc_release",
                "gos_rt_rc_weak_release" => "gos_rt_rc_weak_release",
                "gos_rt_aggr_release_children" => "gos_rt_aggr_release_children",
                // Early-relocating an option-slot release is unsound
                // when the result's payload is EXTRACTED somewhere in
                // the body: the extraction BORROWS the payload blob's
                // children (shared field pointers, no retains), and
                // that borrow's lifetime is invisible to the mention
                // analysis - the relocated release (typically right at
                // the extraction) frees the blob under the borrower.
                // Results that are never extracted-from keep early
                // placement (Option-chain workloads rely on it to keep
                // RAM flat).
                "gos_rt_option_slot_release" if !lends(p.local) => "gos_rt_option_slot_release",
                // A sequence that holds a cleanup gives back its elements at
                // its last use, so the cleanup runs at the cleanup point that
                // follows rather than when the frame returns.
                "gos_rt_vec_free"
                    if !lends(p.local)
                        && !elements_read[p.local.0 as usize]
                        && tcx.is_scope_bound(body.locals[p.local.0 as usize].ty) =>
                {
                    "gos_rt_vec_free"
                }
                _ => continue,
            };
            if !seen.insert((p.local.0, None)) {
                continue;
            }
            let meta = if release == "gos_rt_aggr_release_children" {
                match args.get(1) {
                    Some(Operand::Const(ConstValue::Str(sym))) => Some(sym.clone()),
                    _ => continue,
                }
            } else {
                None
            };
            candidates.push((p.local, release, meta, None));
        }
    }
    if candidates.is_empty() {
        return;
    }

    // Weak references make drop timing observable: a `Weak` created from
    // a local in this frame must keep observing it alive until the frame
    // ends, exactly as the VM does. When the body creates any weak
    // reference, the RC locals keep their at-return placement; guarded
    // aggregates and option holders cannot be downgraded and stay
    // eligible.
    let has_downgrade = body.blocks.iter().any(|b| {
        b.stmts.iter().any(|st| {
            matches!(
                &st.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, .. },
                    ..
                } if *name == "gos_rt_rc_downgrade"
            )
        }) || matches!(
            &b.terminator,
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(n)),
                ..
            } if n == "gos_rt_rc_downgrade" || n == "downgrade"
        )
    });
    if has_downgrade {
        candidates.retain(|(_, release, _, _)| {
            *release != "gos_rt_rc_release" && *release != "gos_rt_rc_weak_release"
        });
        if candidates.is_empty() {
            return;
        }
    }

    // Real mentions per block, and the Ref pin. A mention is any
    // appearance of the bare local in a non-accounting statement or in
    // a terminator. Constant stores (the zero-inits) don't count.
    let mut pinned: Vec<bool> = vec![false; n_locals];
    // Per local, each block that mentions it in block order: the last
    // statement doing so, and whether the terminator does.
    let mut mentioned: Vec<Vec<BlockMention>> = vec![Vec::new(); n_locals];
    {
        let mark = |l: Local,
                    bi: usize,
                    si: Option<usize>,
                    rebinds: bool,
                    mentioned: &mut Vec<Vec<BlockMention>>| {
            let Some(list) = mentioned.get_mut(l.0 as usize) else {
                return;
            };
            if list.last().is_none_or(|m| m.block != bi) {
                list.push(BlockMention {
                    block: bi,
                    last_stmt: None,
                    term: false,
                    rebinds_first: rebinds,
                });
            }
            let Some(entry) = list.last_mut() else {
                return;
            };
            match si {
                Some(si) => entry.last_stmt = Some(si),
                None => entry.term = true,
            }
        };
        let locals_in_operand = |op: &Operand, out: &mut Vec<Local>| {
            if let Operand::Copy(p) = op {
                out.push(p.local);
            }
        };
        for (bi, block) in body.blocks.iter().enumerate() {
            for (si, stmt) in block.stmts.iter().enumerate() {
                let (place, rvalue) = match &stmt.kind {
                    StatementKind::Assign { place, rvalue } => (place, rvalue),
                    StatementKind::StorageLive(_)
                    | StatementKind::StorageDead(_)
                    | StatementKind::Nop => {
                        // Storage markers / no-ops, not value uses.
                        continue;
                    }
                    StatementKind::SetDiscriminant { place, .. } => {
                        mark(place.local, bi, Some(si), false, &mut mentioned);
                        continue;
                    }
                    StatementKind::StaticStore { value, .. } => {
                        // The stored value is used here; mark its local.
                        let mut ls: Vec<Local> = Vec::new();
                        locals_in_operand(value, &mut ls);
                        for l in ls {
                            mark(l, bi, Some(si), false, &mut mentioned);
                        }
                        continue;
                    }
                    StatementKind::IterSource { dst, source, .. } => {
                        let mut ls: Vec<Local> = Vec::new();
                        locals_in_operand(source, &mut ls);
                        ls.push(dst.local);
                        for l in ls {
                            mark(l, bi, Some(si), false, &mut mentioned);
                        }
                        continue;
                    }
                    StatementKind::IterAdapter {
                        dst,
                        upstream,
                        closure_or_arg,
                        ..
                    } => {
                        let mut ls = vec![dst.local, upstream.local];
                        if let Some(arg) = closure_or_arg {
                            locals_in_operand(arg, &mut ls);
                        }
                        for l in ls {
                            mark(l, bi, Some(si), false, &mut mentioned);
                        }
                        continue;
                    }
                    StatementKind::IterNext {
                        dst_option,
                        iter_place,
                        ..
                    } => {
                        mark(dst_option.local, bi, Some(si), false, &mut mentioned);
                        mark(iter_place.local, bi, Some(si), false, &mut mentioned);
                        continue;
                    }
                };
                let mut ls: Vec<Local> = Vec::new();
                match rvalue {
                    Rvalue::CallIntrinsic { name, args } if accounting(name) => {
                        // The at-return sweep's own release is what this pass
                        // relocates, so it is no use. Any other release gives
                        // up a share the local still holds: the relocated
                        // release and its null must follow it, or it would
                        // read the null and its share would never return.
                        // The entry block zeroing a local's guarded slots
                        // before anything touches it initialises the local;
                        // it holds no share yet.
                        let entry_zeroing = bi == 0
                            && *name == "gos_rt_aggr_zero_guarded"
                            && matches!(args.first(), Some(Operand::Copy(p))
                                if mentioned
                                    .get(p.local.0 as usize)
                                    .is_some_and(Vec::is_empty));
                        if let Some(Operand::Copy(p)) = args.first()
                            && p.projection.is_empty()
                            && !entry_zeroing
                            && !is_return_sweep_release(block, si, p.local, &accounting)
                        {
                            ls.push(p.local);
                        }
                    }
                    Rvalue::Use(Operand::Const(_)) => {
                        // Constant (re)initialisation - the zero-init
                        // pattern; not a use of the heap value.
                    }
                    Rvalue::Ref { place: rp, .. } => {
                        pinned[rp.local.0 as usize] = true;
                        ls.push(rp.local);
                        ls.push(place.local);
                    }
                    Rvalue::Use(op) => {
                        locals_in_operand(op, &mut ls);
                        ls.push(place.local);
                    }
                    Rvalue::BinaryOp { lhs, rhs, .. } => {
                        locals_in_operand(lhs, &mut ls);
                        locals_in_operand(rhs, &mut ls);
                        ls.push(place.local);
                    }
                    Rvalue::UnaryOp { operand, .. } => {
                        locals_in_operand(operand, &mut ls);
                        ls.push(place.local);
                    }
                    Rvalue::CallIntrinsic { args, .. } => {
                        for a in args {
                            locals_in_operand(a, &mut ls);
                        }
                        ls.push(place.local);
                    }
                    Rvalue::Aggregate { operands, .. } => {
                        // An aggregate literal (fixed array, tuple) copies
                        // heap POINTERS out of its operands without
                        // retaining them - the aggregate borrows the
                        // operand locals' shares. Releasing an operand at
                        // its last textual mention would free a node the
                        // aggregate still references, so pin operands to
                        // the return-site release.
                        for a in operands {
                            locals_in_operand(a, &mut ls);
                            if let Operand::Copy(p) = a {
                                pinned[p.local.0 as usize] = true;
                            }
                        }
                        ls.push(place.local);
                    }
                    Rvalue::Repeat { value, .. } => {
                        locals_in_operand(value, &mut ls);
                        ls.push(place.local);
                    }
                    _ => {
                        // Unmodelled rvalue shapes: pin everything they
                        // could mention by pinning the destination and
                        // bailing on precision for this statement.
                        ls.push(place.local);
                    }
                }
                let rebound = rebinds_at(block, si, &accounting);
                for l in ls {
                    mark(l, bi, Some(si), rebound == Some(l), &mut mentioned);
                }
            }
            let mut ls: Vec<Local> = Vec::new();
            match &block.terminator {
                Terminator::Call {
                    callee,
                    args,
                    destination,
                    ..
                } => {
                    // The callee is read by the call as much as an argument
                    // is: a callable value reaches its body through this
                    // operand, so a release hoisted past it would free the
                    // environment the call is about to enter.
                    locals_in_operand(callee, &mut ls);
                    for a in args {
                        locals_in_operand(a, &mut ls);
                    }
                    ls.push(destination.local);
                }
                Terminator::SwitchInt { discriminant, .. } => {
                    locals_in_operand(discriminant, &mut ls);
                }
                Terminator::Assert { cond, msg, .. } => {
                    locals_in_operand(cond, &mut ls);
                    for op in msg.operands() {
                        locals_in_operand(op, &mut ls);
                    }
                }
                Terminator::Drop { place, .. } => {
                    ls.push(place.local);
                }
                _ => {}
            }
            let rebound = match &block.terminator {
                Terminator::Call {
                    callee,
                    args,
                    destination,
                    ..
                } if destination.projection.is_empty()
                    && !std::iter::once(callee).chain(args).any(
                        |op| matches!(op, Operand::Copy(p) if p.local == destination.local),
                    ) =>
                {
                    Some(destination.local)
                }
                _ => None,
            };
            for l in ls {
                mark(l, bi, None, rebound == Some(l), &mut mentioned);
            }
        }
    }
    // A borrowed alias's reads are reads of its source, so the source stays
    // live through the alias's last one, and through the last read of any
    // alias of that alias.
    let mut reach: Vec<(Local, Local)> = Vec::new();
    for &(source, _) in &aliases {
        let mut stack = vec![source];
        let mut seen: Vec<Local> = Vec::new();
        while let Some(at) = stack.pop() {
            for &(s, a) in &aliases {
                if s == at && a != source && !seen.contains(&a) {
                    seen.push(a);
                    stack.push(a);
                }
            }
        }
        for a in seen {
            if !reach.contains(&(source, a)) {
                reach.push((source, a));
            }
        }
    }
    for (source, alias) in &reach {
        let (si, ai) = (source.0 as usize, alias.0 as usize);
        if si >= n_locals || ai >= n_locals || si == ai {
            continue;
        }
        let extra = mentioned[ai].clone();
        let list = &mut mentioned[si];
        for m in extra {
            match list.iter_mut().find(|own| own.block == m.block) {
                Some(own) => {
                    own.last_stmt = match (own.last_stmt, m.last_stmt) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                    own.term |= m.term;
                }
                None => list.push(BlockMention {
                    rebinds_first: false,
                    ..m
                }),
            }
        }
        list.sort_by_key(|m| m.block);
    }

    // Successor map.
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

    // Per candidate: blocks from whose EXIT a mention is reachable.
    // Fixpoint over the reversed edges.
    let mut inserts_after_stmt: Vec<Vec<PendingRelease>> = vec![Vec::new(); n_blocks];
    let mut inserts_at_head: Vec<Vec<ReleaseCandidate>> = vec![Vec::new(); n_blocks];
    // Blocks whose exit reaches a mention, found by walking predecessors back
    // from the mentioning blocks; a stamp per candidate marks them.
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for (bi, list) in succs.iter().enumerate() {
        for &s in list {
            if let Some(p) = preds.get_mut(s) {
                p.push(bi);
            }
        }
    }
    let mut reach_stamp: Vec<u32> = vec![0; n_blocks];
    let mut stamp = 0u32;
    let mut stack: Vec<usize> = Vec::new();
    for (l, release, meta, field) in &candidates {
        let li = l.0 as usize;
        if li >= n_locals || pinned[li] {
            continue;
        }
        stamp += 1;
        stack.clear();
        // A block that rebinds the local before reading it ends the old
        // value's life, so the walk neither starts at it nor passes back
        // through it.
        let rebinds_first = |bi: usize| {
            mentioned[li]
                .iter()
                .any(|m| m.block == bi && m.rebinds_first)
        };
        for m in &mentioned[li] {
            if !m.rebinds_first {
                stack.extend(preds[m.block].iter().copied());
            }
        }
        while let Some(bi) = stack.pop() {
            if reach_stamp[bi] == stamp {
                continue;
            }
            reach_stamp[bi] = stamp;
            if !rebinds_first(bi) {
                stack.extend(preds[bi].iter().copied());
            }
        }
        for m in &mentioned[li] {
            let bi = m.block;
            if reach_stamp[bi] == stamp {
                continue;
            }
            if matches!(body.blocks[bi].terminator, Terminator::Return) {
                // The backstop already covers this block.
                continue;
            }
            if m.term {
                for &s in &succs[bi] {
                    inserts_at_head[s].push((*l, release, meta.clone(), *field));
                }
            } else if let Some(si) = m.last_stmt
                && !moved_out_at(&body.blocks[bi], si, *l, *field)
            {
                inserts_after_stmt[bi].push((si, *l, release, meta.clone(), *field));
            }
        }
    }

    let total: usize = inserts_after_stmt.iter().map(Vec::len).sum::<usize>()
        + inserts_at_head.iter().map(Vec::len).sum::<usize>();
    if total == 0 {
        return;
    }

    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let mut next_unit = body.locals.len();
    let release_stmts = |l: Local,
                         release: &'static str,
                         meta: &Option<String>,
                         field: Option<u32>,
                         span: gossamer_lex::Span,
                         next_unit: &mut usize|
     -> Vec<Statement> {
        let dest = Local(u32::try_from(*next_unit).expect("local overflow"));
        *next_unit += 1;
        let held = match field {
            Some(field) => Place {
                local: l,
                projection: vec![crate::ir::Projection::Field(field)],
            },
            None => Place::local(l),
        };
        let mut args = vec![Operand::Copy(held.clone())];
        if let Some(sym) = meta {
            args.push(Operand::Const(ConstValue::Str(sym.clone())));
        }
        let mut v = vec![Statement {
            kind: StatementKind::Assign {
                place: Place::local(dest),
                rvalue: Rvalue::CallIntrinsic {
                    name: release,
                    args,
                },
            },
            span,
            inlined: None,
        }];
        // Null out so the at-return backstop (and any
        // release-before-reassign) reads an empty value. Guarded
        // aggregates zero their option slots through the meta walk;
        // scalar holders zero the whole slot.
        if release == "gos_rt_aggr_release_children" {
            let dest2 = Local(u32::try_from(*next_unit).expect("local overflow"));
            *next_unit += 1;
            v.push(Statement {
                kind: StatementKind::Assign {
                    place: Place::local(dest2),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_aggr_zero_guarded",
                        args: vec![
                            Operand::Copy(Place::local(l)),
                            Operand::Const(ConstValue::Str(meta.clone().unwrap_or_default())),
                        ],
                    },
                },
                span,
                inlined: None,
            });
        } else {
            v.push(Statement {
                kind: StatementKind::Assign {
                    place: held,
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                },
                span,
                inlined: None,
            });
        }
        v
    };

    let mut new_unit_locals = 0usize;
    for bi in 0..n_blocks {
        let head = std::mem::take(&mut inserts_at_head[bi]);
        let mut after = std::mem::take(&mut inserts_after_stmt[bi]);
        if head.is_empty() && after.is_empty() {
            continue;
        }
        let span = body.blocks[bi].span;
        let orig: Vec<Statement> = std::mem::take(&mut body.blocks[bi].stmts);
        // A statement that copies this local into another place hands the
        // new holder an alias of the same payload, and the copy pass takes
        // that holder's share in the retains anchored right after it. The
        // release belongs after those, so the share the alias keeps is
        // taken before this one is given up.
        for entry in &mut after {
            entry.0 = retain_anchor_end(&orig, entry.0);
        }
        after.sort_by_key(|(si, ..)| *si);
        let mut new_stmts: Vec<Statement> =
            Vec::with_capacity(orig.len() + 2 * (head.len() + after.len()));
        // The retains opening a block take the shares a predecessor's call
        // destination keeps, read from a payload the released local may hold
        // the only reference to, so the head releases follow them.
        let head_at = orig
            .iter()
            .position(|stmt| {
                !matches!(
                    &stmt.kind,
                    StatementKind::Assign {
                        rvalue: Rvalue::CallIntrinsic { name, .. },
                        ..
                    } if is_rc_retain_intrinsic(name)
                )
            })
            .unwrap_or(orig.len());
        let mut head_emitted = false;
        let emit_head = |new_stmts: &mut Vec<Statement>, next_unit: &mut usize| -> usize {
            let before = *next_unit;
            for (l, release, meta, field) in &head {
                new_stmts.extend(release_stmts(*l, release, meta, *field, span, next_unit));
            }
            *next_unit - before
        };
        for (si, stmt) in orig.into_iter().enumerate() {
            if si == head_at {
                new_unit_locals += emit_head(&mut new_stmts, &mut next_unit);
                head_emitted = true;
            }
            new_stmts.push(stmt);
            for (asi, l, release, meta, field) in &after {
                if *asi == si {
                    let before = next_unit;
                    new_stmts.extend(release_stmts(
                        *l,
                        release,
                        meta,
                        *field,
                        span,
                        &mut next_unit,
                    ));
                    new_unit_locals += next_unit - before;
                }
            }
        }
        if !head_emitted {
            new_unit_locals += emit_head(&mut new_stmts, &mut next_unit);
        }
        body.blocks[bi].stmts = new_stmts;
    }
    for _ in 0..new_unit_locals {
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
    }
}

/// A release the early-release pass can move: the local (or the tuple field
/// of it the last element names), the release intrinsic, and its optional
/// meta symbol.
type ReleaseCandidate = (Local, &'static str, Option<String>, Option<u32>);

/// Whether field `field` of a value of type `ty` is a channel end: a tuple
/// whose element there is a `Sender` or a `Receiver`.
fn channel_end_field(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty, field: u32) -> bool {
    use gossamer_types::TyKind;
    let TyKind::Tuple(elems) = tcx.kind_of(ty) else {
        return false;
    };
    elems
        .get(field as usize)
        .is_some_and(|elem| matches!(tcx.kind_of(*elem), TyKind::Sender(_) | TyKind::Receiver(_)))
}

/// The `gos_rt_result_payload_release` kind of an option holder's `Err`
/// payload, for a `Result` whose `Ok` arm is an aggregate the holder walk owns
/// and whose `Err` arm is a counted value: `1` a `String`, `2` a `Vec`, `4` an
/// `errors::Error` cell.
pub(crate) fn holder_err_kind(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> Option<i64> {
    holder_counted_arm_kinds(tcx, ty).and_then(|(ok, err)| (ok == 0).then_some(err))
}

/// For a `Result` holder with one struct arm and one counted arm, such as
/// `Result<String, HttpError>` or `Result<Page, String>`, the payload kinds
/// `(ok, err)` to free with the holder. The struct arm's kind is `0`.
pub(crate) fn holder_counted_arm_kinds(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<(i64, i64)> {
    use gossamer_types::TyKind;
    let TyKind::Adt { def, substs } = tcx.kind_of(ty) else {
        return None;
    };
    if def.local != u32::MAX {
        return None;
    }
    let types = substs.types();
    let ok = *types.first()?;
    let err = *types.get(1)?;
    let is_aggregate = |t: gossamer_types::Ty| {
        let inline = match tcx.kind_of(t) {
            TyKind::Adt { def, .. } => def.local < u32::MAX - 16 && !tcx.is_inline_enum_ty(t),
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            _ => false,
        };
        inline || super::has_counted_blob_meta(tcx, t)
    };
    // A counted node is an enum the shape test above also accepts, so the
    // counted `Ok` arm beside a copy-blob `Err` is recognised first.
    if super::has_counted_blob_meta(tcx, err)
        && let Some(kind) = counted_payload_kind(tcx, ok)
    {
        return Some((i64::from(kind), 0));
    }
    if is_aggregate(ok) {
        return counted_payload_kind(tcx, err).map(|kind| (0, i64::from(kind)));
    }
    None
}

/// The storage kind of an `ok_or` replacement error, in the kinds
/// `gos_rt_result_ok_payload_release` takes (see [`counted_payload_kind`]),
/// `0` a value the carrier does not own. The call
/// consumes the replacement on either arm, so the kind is what lets the arm
/// that discards it give it back.
pub(crate) fn ok_or_err_kind(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> i64 {
    counted_payload_kind(tcx, ty).map_or(0, i64::from)
}

/// Gives every `gos_rt_result_ok_or` call the kind its replacement error is
/// given back by. The method resolves through several dispatch tables, each
/// assembling its own argument list, so the kind is appended once here - where
/// every lowering path's call is already in hand - rather than at each site
/// that can build one. A call that already carries its kind is left alone.
pub(crate) fn complete_ok_or_err_kind(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let local_tys: Vec<gossamer_types::Ty> = body.locals.iter().map(|l| l.ty).collect();
    for block in &mut body.blocks {
        let Terminator::Call { callee, args, .. } = &mut block.terminator else {
            continue;
        };
        let Operand::Const(ConstValue::Str(name)) = callee else {
            continue;
        };
        if name != "gos_rt_result_ok_or" || args.len() != 2 {
            continue;
        }
        let kind = match &args[1] {
            Operand::Copy(p) if p.projection.is_empty() => local_tys
                .get(p.local.0 as usize)
                .map_or(0, |ty| ok_or_err_kind(tcx, *ty)),
            _ => 0,
        };
        args.push(Operand::Const(ConstValue::Int(i128::from(kind))));
    }
}

/// Whether a `Result` / `Option` has an arm holding a counted aggregate blob,
/// which makes a carrier of it an option holder rather than a carrier the
/// payload walk owns.
pub(crate) fn holds_counted_blob_arm(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> bool {
    use gossamer_types::TyKind;
    match tcx.kind_of(ty) {
        TyKind::Adt { def, substs } if def.local == u32::MAX || def.local == u32::MAX - 1 => substs
            .types()
            .iter()
            .take(2)
            .any(|p| has_counted_blob_meta(tcx, *p)),
        _ => false,
    }
}

/// Moves each passthrough share to the front of its block.
///
/// The share is taken at the head of the block a passthrough combinator's call
/// continues in, where the answer is already written. Later passes place the
/// receiver's last-use release at that same head, and a release that runs first
/// would free the blob the answer still names. A share the block takes on a
/// carrier it writes itself - a receiver bound just before the call it is
/// handed to - stays after that write, so it names the value the call reads.
pub(crate) fn lead_passthrough_shares(body: &mut Body) {
    for block in &mut body.blocks {
        let mut leading: Vec<Statement> = Vec::new();
        let mut rest: Vec<Statement> = Vec::new();
        for stmt in std::mem::take(&mut block.stmts) {
            let shared = match &stmt.kind {
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if *name == "gos_rt_option_slot_retain_ok" => match args.first() {
                    Some(Operand::Copy(p)) => Some(p.local),
                    _ => None,
                },
                _ => None,
            };
            let written_before = shared.is_some_and(|local| {
                rest.iter().any(|earlier| {
                    matches!(&earlier.kind, StatementKind::Assign { place, .. }
                        if place.local == local)
                })
            });
            if shared.is_some() && !written_before {
                leading.push(stmt);
            } else {
                rest.push(stmt);
            }
        }
        leading.extend(rest);
        block.stmts = leading;
    }
}

/// Counts the `Err` payload of a `Result` wherever its `Ok` struct is counted.
///
/// The option slot helpers only count a struct payload. If the other side holds
/// a string, vector, or error, each of those calls needs a matching
/// `gos_rt_result_payload_retain` or release for it. This covers variables,
/// values behind `&mut`, vector and array elements, and `Result` values stored
/// in a new struct. Struct fields are already handled with the struct.
pub(crate) fn pair_holder_err_arm_calls(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let n_locals = body.locals.len();
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let local_tys: Vec<gossamer_types::Ty> = body.locals.iter().map(|l| l.ty).collect();
    let mut sinks = 0usize;
    for block in &mut body.blocks {
        let mut stmts: Vec<Statement> = Vec::with_capacity(block.stmts.len());
        for stmt in std::mem::take(&mut block.stmts) {
            let paired = paired_err_arm_calls(&stmt, stmts.last(), &local_tys, tcx);
            let span = stmt.span;
            stmts.push(stmt);
            for (helper, place, (ok_kind, err_kind)) in paired {
                let sink = Local(u32::try_from(n_locals + sinks).expect("local overflow"));
                sinks += 1;
                stmts.push(Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(sink),
                        rvalue: Rvalue::CallIntrinsic {
                            name: helper,
                            args: vec![
                                Operand::Copy(place),
                                Operand::Const(ConstValue::Int(i128::from(ok_kind))),
                                Operand::Const(ConstValue::Int(i128::from(err_kind))),
                            ],
                        },
                    },
                    span,
                    inlined: None,
                });
            }
        }
        block.stmts = stmts;
    }
    for _ in 0..sinks {
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
    }
}

/// The calls [`pair_holder_err_arm_calls`] adds after `stmt`, each with its
/// place and payload kinds. `previous` is the statement before `stmt`.
fn paired_err_arm_calls(
    stmt: &Statement,
    previous: Option<&Statement>,
    local_tys: &[gossamer_types::Ty],
    tcx: &gossamer_types::TyCtxt,
) -> Vec<(&'static str, Place, (i64, i64))> {
    const RETAIN: &str = "gos_rt_result_payload_retain";
    const RELEASE: &str = "gos_rt_result_payload_release";
    let StatementKind::Assign {
        rvalue: Rvalue::CallIntrinsic { name, args },
        ..
    } = &stmt.kind
    else {
        return Vec::new();
    };
    let Some(Operand::Copy(counted)) = args.first() else {
        return Vec::new();
    };
    let helper = match *name {
        "gos_rt_option_slot_release" => RELEASE,
        "gos_rt_option_slot_retain" => RETAIN,
        "gos_rt_aggr_retain_children" => {
            // A struct that was just built from its field values.
            let Some(StatementKind::Assign {
                place,
                rvalue: Rvalue::Aggregate { operands, .. },
            }) = previous.map(|s| &s.kind)
            else {
                return Vec::new();
            };
            if place != counted {
                return Vec::new();
            }
            return operands
                .iter()
                .enumerate()
                .filter_map(|(index, operand)| {
                    let Operand::Copy(value) = operand else {
                        return None;
                    };
                    if !value.projection.is_empty() {
                        return None;
                    }
                    let ty = *local_tys.get(value.local.0 as usize)?;
                    // Other carriers are counted when the struct is built.
                    if !is_option_slot_holder(tcx, ty) {
                        return None;
                    }
                    let kinds = holder_counted_arm_kinds(tcx, ty)?;
                    let mut field = counted.clone();
                    field
                        .projection
                        .push(crate::ir::Projection::Field(u32::try_from(index).ok()?));
                    Some((RETAIN, field, kinds))
                })
                .collect();
        }
        _ => return Vec::new(),
    };
    let Some(&ty) = local_tys.get(counted.local.0 as usize) else {
        return Vec::new();
    };
    use gossamer_types::TyKind;
    let mut place = counted.clone();
    let slot_ty = match (counted.projection.as_slice(), tcx.kind_of(ty)) {
        ([], TyKind::Ref { inner, .. }) => {
            place.projection.push(crate::ir::Projection::Deref);
            *inner
        }
        ([], _) => ty,
        ([crate::ir::Projection::Deref], TyKind::Ref { inner, .. }) => *inner,
        // An element reached through fields or a reference. A field itself is
        // counted with the struct it belongs to.
        ([.., crate::ir::Projection::Index(_)], _) => {
            match super::slots::projected_ty(tcx, ty, &counted.projection) {
                Some(slot_ty) => slot_ty,
                None => return Vec::new(),
            }
        }
        _ => return Vec::new(),
    };
    holder_counted_arm_kinds(tcx, slot_ty)
        .map(|kinds| (helper, place, kinds))
        .into_iter()
        .collect()
}

/// Gives a `String`, `Vec`, `json::Value`, or boxed enum parameter the body rebinds an
/// owned local in its place.
///
/// A parameter is the caller's value, borrowed for the call, while a value the
/// body assigns to it (`s = f"{s}!"`, `s += "z"`) is the frame's own. The body
/// works on a local that takes a share of the argument at entry, so every
/// owner rule applies to it: the value it holds when rebound or when the frame
/// returns is released, and an in-place append never writes the caller's
/// string, since the local's share keeps the count above one.
pub(crate) fn shadow_rebound_counted_parameters(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let arity = body.arity as usize;
    if arity == 0 || body.blocks.is_empty() {
        return;
    }
    let n_locals = body.locals.len();
    let rebinds = |block: &crate::ir::BasicBlock, local: Local| {
        let whole = |p: &Place| p.local == local && p.projection.is_empty();
        block
            .stmts
            .iter()
            .any(|stmt| matches!(&stmt.kind, StatementKind::Assign { place, .. } if whole(place)))
            || matches!(&block.terminator, Terminator::Call { destination, .. } if whole(destination))
    };
    // A `json::Value` has one owner and no count, so a store through a `&mut`
    // of the parameter would free the caller's value.
    let passes_by_mut = |block: &crate::ir::BasicBlock, local: Local| {
        block.stmts.iter().any(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign {
                rvalue: Rvalue::Ref { mutable: true, place },
                ..
            } if place.local == local && place.projection.is_empty())
        })
    };
    for i in 1..=arity.min(n_locals.saturating_sub(1)) {
        let decl = &body.locals[i];
        let counted = matches!(tcx.kind_of(decl.ty), gossamer_types::TyKind::String)
            || (tcx.is_payload_enum(decl.ty) && tcx.is_rc_managed(decl.ty));
        let json = matches!(tcx.kind_of(decl.ty), gossamer_types::TyKind::JsonValue);
        let vec = matches!(
            tcx.kind_of(decl.ty),
            gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
        );
        if decl.region || !(counted || json || vec) {
            continue;
        }
        let param = Local(u32::try_from(i).expect("local index fits in u32"));
        if !body
            .blocks
            .iter()
            .any(|block| rebinds(block, param) || (json && passes_by_mut(block, param)))
        {
            continue;
        }
        let shadow = Local(u32::try_from(body.locals.len()).expect("local index fits in u32"));
        body.locals.push(LocalDecl {
            mutable: true,
            ..body.locals[i].clone()
        });
        for block in &mut body.blocks {
            crate::lower::builder::rename_local_in_block(block, param, shadow);
        }
        let span = body.blocks[0].span;
        body.blocks[0].stmts.insert(
            0,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(shadow),
                    rvalue: Rvalue::Use(Operand::Copy(Place::local(param))),
                },
                span,
                inlined: None,
            },
        );
        // A vector is owned this way only where the shadow counts every value it
        // is given; elsewhere the parameter stays the caller's.
        if vec && !super::rebound_vec_owners(body, tcx)[shadow.0 as usize] {
            body.blocks[0].stmts.remove(0);
            for block in &mut body.blocks {
                crate::lower::builder::rename_local_in_block(block, shadow, param);
            }
            body.locals.pop();
        }
    }
}

/// Gives each `Map`, `Set`, deque, or heap parameter the body reassigns a local
/// variable in its place, and returns the variables.
///
/// The variable starts as a clone, so the release passes free it like any other
/// local. [`count_rebound_tables`] replaces the clone afterwards.
pub(crate) fn shadow_rebound_tables(body: &mut Body, tcx: &gossamer_types::TyCtxt) -> Vec<Local> {
    let mut shadows = Vec::new();
    for i in 1..=(body.arity as usize).min(body.locals.len().saturating_sub(1)) {
        let param = Local(u32::try_from(i).expect("local index fits in u32"));
        let Some(clone) = super::param_reads::table_clone_symbol(tcx, body.locals[i].ty) else {
            continue;
        };
        let whole = |place: &Place| place.local == param && place.projection.is_empty();
        let reassigned = body.blocks.iter().any(|block| {
            block.stmts.iter().any(
                |stmt| matches!(&stmt.kind, StatementKind::Assign { place, .. } if whole(place)),
            ) || matches!(&block.terminator, Terminator::Call { destination, .. } if whole(destination))
        });
        if body.locals[i].region || !reassigned {
            continue;
        }
        let shadow = Local(u32::try_from(body.locals.len()).expect("local index fits in u32"));
        body.locals.push(LocalDecl {
            mutable: true,
            ..body.locals[i].clone()
        });
        let first = BlockId(u32::try_from(body.blocks.len()).expect("block index fits in u32"));
        for block in &mut body.blocks {
            crate::lower::builder::rename_local_in_block(block, param, shadow);
            super::iterators::retarget(&mut block.terminator, BlockId(0), first);
        }
        let entry = crate::ir::BasicBlock {
            id: BlockId(0),
            stmts: Vec::new(),
            terminator: Terminator::Call {
                callee: Operand::Const(ConstValue::Str(clone.to_string())),
                args: vec![Operand::Copy(Place::local(param))],
                destination: Place::local(shadow),
                target: Some(first),
            },
            span: body.blocks[0].span,
            terminator_span: None,
            terminator_inlined: body.blocks[0].terminator_inlined.clone(),
        };
        let mut moved = std::mem::replace(&mut body.blocks[0], entry);
        moved.id = first;
        body.blocks.push(moved);
        shadows.push(shadow);
    }
    shadows
}

/// Replaces the clone each of `shadows` starts with by the caller's value and an
/// added reference, so a function that edits its parameter in place copies
/// nothing.
pub(crate) fn count_rebound_tables(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    shadows: &[Local],
) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for &shadow in shadows {
        let Some((retain, _)) =
            super::tables::table_share_helpers(tcx, body.locals[shadow.0 as usize].ty)
        else {
            continue;
        };
        let sink = Local(u32::try_from(body.locals.len()).expect("local index fits in u32"));
        for block in &mut body.blocks {
            let Terminator::Call {
                args,
                destination,
                target: Some(target),
                ..
            } = &block.terminator
            else {
                continue;
            };
            if destination.local != shadow
                || !matches!(args.first(), Some(Operand::Copy(arg))
                    if (1..=body.arity).contains(&arg.local.0))
            {
                continue;
            }
            let assign = |place: Place, rvalue: Rvalue| Statement {
                kind: StatementKind::Assign { place, rvalue },
                span: block.span,
                inlined: None,
            };
            let entry = [
                assign(Place::local(shadow), Rvalue::Use(args[0].clone())),
                assign(
                    Place::local(sink),
                    Rvalue::CallIntrinsic {
                        name: retain,
                        args: args.clone(),
                    },
                ),
            ];
            let target = *target;
            block.stmts.extend(entry);
            block.terminator = Terminator::Goto { target };
            body.locals.push(LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            break;
        }
    }
}

/// Gives a by-value payload-enum parameter a share of its own.
///
/// A `mut` parameter is the callee's value, not the caller's variable, so a
/// body that rebinds one through a `&mut` borrow owns whatever the slot ends
/// up holding: it takes a share at entry and gives one back at its death, so
/// the release the rebinding makes is the frame's own and the value the slot
/// ends with is the frame's to hand on.
pub(crate) fn own_rebound_enum_parameters(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let arity = body.arity as usize;
    if arity == 0 || body.locals.is_empty() {
        return;
    }
    let n_locals = body.locals.len();
    let mut rebound: Vec<Local> = Vec::new();
    for i in 1..=arity.min(n_locals - 1) {
        if body.locals[i].region || !tcx.is_payload_enum(body.locals[i].ty) {
            continue;
        }
        let local = Local(u32::try_from(i).expect("local index fits in u32"));
        let borrowed = body.blocks.iter().flat_map(|b| b.stmts.iter()).any(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::Ref {
                        mutable: true,
                        place,
                    },
                    ..
                } if place.local == local && place.projection.is_empty()
            )
        });
        if borrowed {
            rebound.push(local);
        }
    }
    if rebound.is_empty() {
        return;
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let fresh_unit = |body: &mut Body| -> Local {
        let local = Local(u32::try_from(body.locals.len()).expect("local index fits in u32"));
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        local
    };
    for &param in &rebound {
        for bi in 0..body.blocks.len() {
            if !matches!(body.blocks[bi].terminator, Terminator::Return) {
                continue;
            }
            let span = body.blocks[bi].span;
            let dest = fresh_unit(body);
            body.blocks[bi]
                .stmts
                .push(rc_call_stmt("gos_rt_rc_release", dest, param, span));
        }
        let span = body.blocks[0].span;
        let dest = fresh_unit(body);
        body.blocks[0]
            .stmts
            .insert(0, rc_call_stmt("gos_rt_rc_retain", dest, param, span));
    }
}

/// Releases what a store through a `&mut` reference displaced.
///
/// A `&mut <payload enum>` receiver names the caller's slot, so
/// `*self = Variant(..)` rebinds the caller's binding: the node the slot held
/// loses the share the binding gave it, and the callee is the only side that
/// can see both values. A `&mut` struct, tuple, or by-value enum names the
/// caller's words, whose counted fields lose their shares the same way. The
/// release follows the store, so a replacement built from the old value keeps
/// it alive until the slot no longer names it.
pub(crate) fn release_displaced_enum_targets(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    release_displaced_aggregates(body, tcx);
    let n_locals = body.locals.len();
    let pointee_of = |local: Local| -> Option<gossamer_types::Ty> {
        let i = local.0 as usize;
        if i >= n_locals {
            return None;
        }
        let gossamer_types::TyKind::Ref {
            mutability: gossamer_types::Mutbl::Mut,
            inner,
        } = tcx.kind_of(body.locals[i].ty)
        else {
            return None;
        };
        tcx.mut_ref_names_variable(*inner).then_some(*inner)
    };
    let mut sites: Vec<(usize, usize, Local, gossamer_types::Ty)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if place.projection.as_slice() != [crate::ir::Projection::Deref]
                || matches!(rvalue, Rvalue::Use(Operand::Const(_)))
            {
                continue;
            }
            if let Some(pointee) = pointee_of(place.local) {
                sites.push((bi, si, place.local, pointee));
            }
        }
    }
    if sites.is_empty() {
        return;
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for (bi, si, reference, pointee) in sites.into_iter().rev() {
        let span = body.blocks[bi].stmts[si].span;
        let mut push_local = |ty: gossamer_types::Ty| -> Local {
            let local = Local(u32::try_from(body.locals.len()).expect("local index fits in u32"));
            body.locals.push(LocalDecl {
                ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            local
        };
        let old = push_local(pointee);
        let dest = push_local(unit_ty);
        body.blocks[bi]
            .stmts
            .insert(si + 1, rc_call_stmt("gos_rt_rc_release", dest, old, span));
        body.blocks[bi].stmts.insert(
            si,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(old),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_load",
                        args: vec![
                            Operand::Copy(Place::local(reference)),
                            Operand::Const(ConstValue::Int(0)),
                        ],
                    },
                },
                span,
                inlined: None,
            },
        );
    }
}

/// The aggregate half of [`release_displaced_enum_targets`]: before a store
/// `*r = value` through a `&mut` to a struct, tuple, or by-value enum, the
/// old words are read into a local of their own, whose counted fields are
/// released after the store. A local stored whole is copied, as a whole-local
/// assignment is: the frame still releases it, so the referent takes a share
/// of each counted field of its own, before the old value gives its shares
/// back so that storing a copy of the old value keeps it alive.
fn release_displaced_aggregates(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    use gossamer_types::TyKind;
    let n_locals = body.locals.len();
    let pointee_of = |local: Local| -> Option<gossamer_types::Ty> {
        let decl = body.locals.get(local.0 as usize)?;
        let TyKind::Ref {
            mutability: gossamer_types::Mutbl::Mut,
            inner,
        } = tcx.kind_of(decl.ty)
        else {
            return None;
        };
        let aggregate = match tcx.kind_of(*inner) {
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            TyKind::Adt { def, .. } => {
                def.local < u32::MAX - 16
                    && !tcx.is_rc_managed(*inner)
                    && !tcx.is_inline_enum_ty(*inner)
                    && tcx.struct_field_tys(*def).is_some()
            }
            _ => false,
        };
        (aggregate && !aggregate_rc_field_paths(tcx, *inner).is_empty()).then_some(*inner)
    };
    let mut sites: Vec<(usize, usize, Local, gossamer_types::Ty, Option<Local>)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if place.projection.as_slice() != [crate::ir::Projection::Deref]
                || (place.local.0 as usize) >= n_locals
                || matches!(rvalue, Rvalue::Use(Operand::Const(_)))
            {
                continue;
            }
            let Some(pointee) = pointee_of(place.local) else {
                continue;
            };
            let copied = match rvalue {
                Rvalue::Use(Operand::Copy(src))
                    if src.projection.is_empty()
                        && (src.local.0 as usize) < n_locals
                        && body.locals[src.local.0 as usize].ty == pointee =>
                {
                    Some(src.local)
                }
                _ => None,
            };
            sites.push((bi, si, place.local, pointee, copied));
        }
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for (bi, si, reference, pointee, copied) in sites.into_iter().rev() {
        let span = body.blocks[bi].stmts[si].span;
        let mut push_local = |ty: gossamer_types::Ty| -> Local {
            let local = Local(u32::try_from(body.locals.len()).expect("local index fits in u32"));
            body.locals.push(LocalDecl {
                ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            local
        };
        let old = push_local(pointee);
        let mut releases = Vec::new();
        let mut shares = Vec::new();
        for (path, kind) in aggregate_rc_field_paths(tcx, pointee) {
            let field_ty = holder_copies::field_ty_at(tcx, pointee, &path);
            let string = matches!(kind, FieldRcKind::Rc)
                && field_ty.is_some_and(|t| matches!(tcx.kind_of(t), TyKind::String));
            let name = match kind {
                FieldRcKind::Rc if string => "gos_rt_str_free_typed",
                FieldRcKind::Carrier { .. } => "gos_rt_result_payload_release",
                other => other.helpers().1,
            };
            let mut stmt = field_rc_call_stmt(name, push_local(unit_ty), old, &path, span);
            push_carrier_kinds(&mut stmt, kind);
            releases.push(stmt);
            if let Some(src) = copied {
                let share = match kind {
                    FieldRcKind::Rc if string => "gos_rt_str_retain_typed",
                    FieldRcKind::Carrier { .. } => "gos_rt_result_payload_retain",
                    other => match other.value_container_helpers() {
                        Some((clone, _)) => clone,
                        None => other.helpers().0,
                    },
                };
                let mut stmt = field_rc_call_stmt(share, push_local(unit_ty), src, &path, span);
                push_carrier_kinds(&mut stmt, kind);
                shares.push(stmt);
            }
        }
        shares.extend(releases);
        let releases = shares;
        let stmts = &mut body.blocks[bi].stmts;
        stmts.splice(si + 1..si + 1, releases);
        stmts.insert(
            si,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(old),
                    rvalue: Rvalue::Use(Operand::Copy(Place {
                        local: reference,
                        projection: vec![crate::ir::Projection::Deref],
                    })),
                },
                span,
                inlined: None,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::holds_counted_blob_arm;
    use gossamer_types::{Substs, TyCtxt, TyKind};

    #[test]
    fn container_copy_metadata_does_not_make_its_carrier_a_blob_holder() {
        let mut tcx = TyCtxt::new();
        let string = tcx.intern(TyKind::String);
        let map = tcx.intern(TyKind::HashMap {
            key: string,
            value: string,
            ordered: false,
        });
        let vector = tcx.intern(TyKind::Vec(string));
        let tuple = tcx.intern(TyKind::Tuple(vec![string, string]));
        for (payload, expected) in [(map, false), (vector, false), (tuple, true)] {
            tcx.register_aggr_copy_meta(payload, "copy_meta_for_other_context");
            let carrier = tcx.intern(TyKind::Adt {
                def: gossamer_resolve::DefId::local(u32::MAX - 1),
                substs: Substs::from_types([payload]),
            });
            assert_eq!(holds_counted_blob_arm(&tcx, carrier), expected);
        }
    }
}
