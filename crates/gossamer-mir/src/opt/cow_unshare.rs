// Copies of a vector share its element buffer until one of them writes
// (the runtime's `vec_share` / `vec_unshare`). A write through an element of
// a vector - `rows[i].push(x)`, `grid[i][j] = v`, `bags[i].items[0] = 1` -
// reaches a nested vector whose header the buffer holds, and two vectors
// sharing that buffer hold the same nested header. Each vector on the path
// is therefore given a buffer of its own, outermost first, before the
// element read the write goes through, so the header the write reaches is
// the writer's own.
//
// The stores the backends emit inline (`gos_rt_vec_set_i64` and the other
// element writers below) do not pass through the runtime, so the vector they
// write is given its own buffer before the store; inside a loop nothing in
// which can share the vector again, once before the loop.

/// Runtime calls that write the vector at the argument index given.
const COW_VEC_WRITERS: &[(&str, usize)] = &[
    ("gos_rt_vec_assign", 0),
    ("gos_rt_vec_clear", 0),
    ("gos_rt_vec_compact_elems", 0),
    ("gos_rt_vec_copy_from_slice", 0),
    ("gos_rt_vec_copy_range_unchecked", 0),
    ("gos_rt_vec_copy_within", 0),
    ("gos_rt_vec_extend", 0),
    ("gos_rt_vec_fill_range_unchecked", 0),
    ("gos_rt_vec_insert_at", 0),
    ("gos_rt_vec_insert_safe", 0),
    ("gos_rt_vec_insert_slots_safe", 0),
    ("gos_rt_vec_pop", 0),
    ("gos_rt_vec_pop_into", 0),
    ("gos_rt_vec_pop_opt", 0),
    ("gos_rt_vec_push", 0),
    ("gos_rt_vec_push_i128", 0),
    ("gos_rt_vec_push_i64", 0),
    ("gos_rt_vec_push_take", 0),
    ("gos_rt_vec_remove_at", 0),
    ("gos_rt_vec_remove_safe", 0),
    ("gos_rt_vec_reserve_at_least", 0),
    ("gos_rt_vec_reserve_exact", 0),
    ("gos_rt_vec_reverse", 0),
    ("gos_rt_vec_set_i128", 0),
    ("gos_rt_vec_set_i64", 0),
    ("gos_rt_vec_set_i64_unchecked", 0),
    ("gos_rt_vec_set_slots", 0),
    ("gos_rt_vec_sort_by_aggr", 0),
    ("gos_rt_vec_sort_by_f64", 0),
    ("gos_rt_vec_sort_by_f64_in_place", 0),
    ("gos_rt_vec_sort_by_i64", 0),
    ("gos_rt_vec_sort_by_i64_in_place", 0),
    ("gos_rt_vec_sort_f64", 0),
    ("gos_rt_vec_sort_i64", 0),
    ("gos_rt_vec_sort_str", 0),
    ("gos_rt_vec_sort_tuple", 0),
    ("gos_rt_vec_swap_i64", 0),
    ("gos_rt_vec_swap_safe", 0),
    ("gos_rt_vec_swap_unchecked", 0),
    ("gos_rt_vec_truncate", 0),
    ("gos_rt_vec_window", 0),
    ("gos_rt_par_chunks", 1),
    ("gos_rt_map_entries_into", 1),
    ("gos_rt_map_entries_into_u64", 1),
];

/// The writers the backends may lower to inline stores, the pops LLVM lowers
/// to a length decrement and a load of the last element, and the pushes,
/// which LLVM appends inline into spare capacity: each is given its own buffer
/// before the call, and a push then calls the entry that does not check again.
const COW_INLINE_WRITERS: &[&str] = &[
    "gos_rt_vec_pop_into",
    "gos_rt_vec_pop_opt",
    "gos_rt_vec_push",
    "gos_rt_vec_push_owned",
    "gos_rt_vec_push_take",
    "gos_rt_vec_set_i64",
    "gos_rt_vec_set_i64_unchecked",
    "gos_rt_vec_swap_i64",
    "gos_rt_vec_swap_safe",
    "gos_rt_vec_swap_unchecked",
    "gos_rt_vec_copy_range_unchecked",
    "gos_rt_vec_fill_range_unchecked",
];

/// Calls that write the vector in argument 0 and only read their other
/// arguments.
const COW_ELEMENT_WRITERS: &[&str] = &[
    "gos_rt_vec_insert_at",
    "gos_rt_vec_insert_safe",
    "gos_rt_vec_insert_slots_safe",
    "gos_rt_vec_push",
    "gos_rt_vec_push_i128",
    "gos_rt_vec_push_i64",
    "gos_rt_vec_push_owned",
    "gos_rt_vec_push_take",
    "gos_rt_vec_set_i128",
    "gos_rt_vec_set_i64",
    "gos_rt_vec_set_i64_unchecked",
    "gos_rt_vec_set_slots",
];

/// Reads answering an element of the vector in argument 0: its word (a
/// nested vector's header) or its address.
const COW_ELEMENT_READS: &[&str] = &[
    "gos_rt_vec_get_i128",
    "gos_rt_vec_get_i64",
    "gos_rt_vec_get_i64_unchecked",
    "gos_rt_vec_get_ptr",
    "gos_rt_vec_get_ptr_unchecked",
];

const COW_UNSHARE: &str = "gos_rt_vec_unshare";

/// The read of an `Option` or `Result` cell's value: what it answers may be a
/// vector the cell holds, so a write through it reaches the cell.
const COW_PAYLOAD_READ: &str = "gos_rt_result_payload";

/// Where a local's value came from, as far as the write path cares.
#[derive(Clone, Copy)]
enum CowOrigin {
    /// An element read of `container` at this site.
    Element {
        container: Local,
        site: CowSite,
        /// Whether the read answers the element's address rather than its word.
        address: bool,
    },
    /// A copy of another local.
    Copy(Local),
    /// A field read through another local, a pointer to an element.
    Through(Local),
}

/// A call site: the terminator of `block`, or its statement `stmt`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CowSite {
    block: usize,
    stmt: Option<usize>,
}

fn cow_call_name(callee: &Operand) -> Option<&str> {
    match callee {
        Operand::Const(ConstValue::Str(name)) => Some(name.as_str()),
        _ => None,
    }
}

fn cow_operand_local(op: &Operand) -> Option<Local> {
    match op {
        Operand::Copy(place) if place.projection.is_empty() => Some(place.local),
        _ => None,
    }
}

/// The local an operand reads from, whole or through a field or element.
fn cow_operand_base(op: &Operand) -> Option<Local> {
    match op {
        Operand::Copy(place) => Some(place.local),
        Operand::Const(_) | Operand::FnRef { .. } => None,
    }
}

/// Gives every vector a write reaches through an element a buffer of its
/// own first (see the module comment).
fn unshare_written_vectors(body: &mut Body, tcx: &TyCtxt, effects: &ProgramEffects) {
    const OWNED_PUSH: &str = "gos_rt_vec_push_owned";
    name_indexed_vectors(body, tcx);
    let mut scan = cow_scan(body, tcx, effects);
    keep_walked_rows_in_place(body, tcx, &mut scan);
    let (mut sites, mut hoists) = cow_unshare_sites(body, tcx, effects, scan);
    let unshared = never_shared_vectors(body);
    if !unshared.is_empty() {
        for vecs in sites.values_mut() {
            vecs.retain(|v| !unshared.contains(v));
        }
        sites.retain(|_, vecs| !vecs.is_empty());
        for hoist in &mut hoists {
            hoist.actions.retain(|action| {
                !matches!(action, CowHoistAction::Unshare(place, _)
                    if place.projection.is_empty() && unshared.contains(&place.local))
            });
        }
        hoists.retain(|hoist| !hoist.actions.is_empty());
    }
    cow_insert_unshares(body, tcx, sites);
    cow_apply_hoists(body, tcx, hoists);
    // Every push onto a local was checked above, or known to need no check.
    let checked = |args: &[Operand]| args.first().and_then(cow_operand_local).is_some();
    for block in &mut body.blocks {
        for stmt in &mut block.stmts {
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &mut stmt.kind
                && *name == "gos_rt_vec_push"
                && checked(args)
            {
                *name = OWNED_PUSH;
            }
        }
        if let Terminator::Call { callee, args, .. } = &mut block.terminator
            && matches!(callee, Operand::Const(ConstValue::Str(name)) if name == "gos_rt_vec_push")
            && checked(args)
        {
            *callee = Operand::Const(ConstValue::Str(OWNED_PUSH.to_string()));
        }
    }
}

/// Vectors this body builds that no copy can share: each is defined once, by
/// a constructor that answers a fresh vector, and is only read, written in
/// place, measured, freed, or moved out as the body returns. A write to one
/// needs no check that its buffer is its own.
fn never_shared_vectors(body: &Body) -> HashSet<Local> {
    let mut candidates: HashMap<Local, usize> = HashMap::new();
    for block in &body.blocks {
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && cow_call_name(callee).is_some_and(|name| FRESH_VEC_CTORS.contains(&name))
        {
            *candidates.entry(destination.local).or_insert(0) += 1;
        }
    }
    candidates
        .into_iter()
        .filter(|&(v, defs)| defs == 1 && only_unsharing_uses(body, v))
        .map(|(v, _)| v)
        .collect()
}

/// Constructors that answer a vector no other value holds.
const FRESH_VEC_CTORS: &[&str] = &[
    "gos_rt_vec_new",
    "gos_rt_vec_new_typed",
    "gos_rt_vec_repeat_primitive",
    "gos_rt_vec_with_capacity",
    "gos_rt_vec_with_capacity_typed",
];

/// Whether argument `index` of the call `name` leaves the vector it is handed
/// unshared: a read, a write in place, its length, or its free.
fn keeps_unshared(name: &str, index: usize) -> bool {
    COW_VEC_WRITERS
        .iter()
        .any(|(writer, at)| *writer == name && *at == index)
        || (index == 0 && COW_ELEMENT_READS.contains(&name))
        || (index == 0
            && matches!(
                name,
                "gos_rt_len"
                    | "gos_rt_vec_len"
                    | "gos_rt_vec_is_empty"
                    | "gos_rt_vec_capacity"
                    | "gos_rt_vec_settle_narrow"
                    | "gos_rt_vec_free"
                    | "gos_rt_vec_free_unless_returned"
                    | COW_UNSHARE
            ))
        || (name == "gos_rt_vec_free_unless_returned" && index == 1)
}

/// Whether every use of `v` in `body` leaves it unshared: the empty value a
/// slot starts with, its one constructor, calls that keep it unshared, and a
/// move into the return slot as the body returns.
fn only_unsharing_uses(body: &Body, v: Local) -> bool {
    let operands_keep = |args: &[Operand], name: Option<&str>| {
        args.iter().enumerate().all(|(index, arg)| match arg {
            Operand::Copy(place) if place.local == v => {
                place.projection.is_empty() && name.is_some_and(|n| keeps_unshared(n, index))
            }
            _ => true,
        })
    };
    for block in &body.blocks {
        let returns = matches!(block.terminator, Terminator::Return);
        for stmt in &block.stmts {
            if !crate::opt::stmt_mentions_local(stmt, v) {
                continue;
            }
            let fine = match &stmt.kind {
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, args },
                } => place.local != v && operands_keep(args, Some(name)),
                // The empty value a slot starts with shares nothing.
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Const(_)),
                } => place.local == v && place.projection.is_empty(),
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(source)),
                } => {
                    returns
                        && place.local == Local::RETURN
                        && place.projection.is_empty()
                        && source.local == v
                        && source.projection.is_empty()
                }
                _ => false,
            };
            if !fine {
                return false;
            }
        }
        if crate::opt::term_mentions_local(&block.terminator, v) {
            let Terminator::Call {
                callee,
                args,
                destination,
                ..
            } = &block.terminator
            else {
                return false;
            };
            let name = cow_call_name(callee);
            let defines = destination.local == v;
            if (defines && !name.is_some_and(|n| FRESH_VEC_CTORS.contains(&n)))
                || !operands_keep(args, name)
            {
                return false;
            }
        }
    }
    true
}

/// Splits a read through an index of a vector that is itself reached through a
/// field or an element (`x = s.rows[i]`) so the vector is a local of its own,
/// which a check can name.
fn name_indexed_vectors(body: &mut Body, tcx: &TyCtxt) {
    for b in 0..body.blocks.len() {
        let mut s = 0;
        while s < body.blocks[b].stmts.len() {
            let stmt = &body.blocks[b].stmts[s];
            let split = match &stmt.kind {
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(src)) | Rvalue::Ref { place: src, .. },
                } if place.projection.is_empty()
                    && cow_ty_is_writable(tcx, body.locals[place.local.0 as usize].ty) =>
                {
                    (1..src.projection.len()).find_map(|step| {
                        if !matches!(src.projection[step], Projection::Index(_)) {
                            return None;
                        }
                        let holder = Place {
                            local: src.local,
                            projection: src.projection[..step].to_vec(),
                        };
                        let ty = crate::uniqueness::place_ty(tcx, body, &holder)?;
                        cow_ty_is_vec(tcx, ty).then_some((holder, ty))
                    })
                }
                _ => None,
            };
            if let Some((holder, ty)) = split {
                let span = stmt.span;
                let inlined = stmt.inlined.clone();
                let steps = holder.projection.len();
                let named = Local(u32::try_from(body.locals.len()).unwrap_or(u32::MAX));
                body.locals.push(LocalDecl {
                    ty,
                    debug_name: None,
                    mutable: false,
                    region: false,
                });
                if let StatementKind::Assign {
                    rvalue: Rvalue::Use(Operand::Copy(src)) | Rvalue::Ref { place: src, .. },
                    ..
                } = &mut body.blocks[b].stmts[s].kind
                {
                    src.local = named;
                    src.projection.drain(..steps);
                }
                body.blocks[b].stmts.insert(
                    s,
                    Statement {
                        kind: StatementKind::Assign {
                            place: Place::local(named),
                            rvalue: Rvalue::Use(Operand::Copy(holder)),
                        },
                        span,
                        inlined,
                    },
                );
            }
            s += 1;
        }
    }
}

/// Whether `src` reads an element of the vector its local holds.
fn cow_reads_through_index(body: &Body, tcx: &TyCtxt, src: &Place) -> bool {
    matches!(src.projection.first(), Some(Projection::Index(_)))
        && cow_ty_is_vec(tcx, body.locals[src.local.0 as usize].ty)
}

/// The element reads, writes, and inline stores of a body.
struct CowScan {
    origins: HashMap<Local, Vec<CowOrigin>>,
    sinks: Vec<(Local, CowSite)>,
    inline_writes: Vec<(Local, CowSite)>,
}

fn cow_scan(body: &Body, tcx: &TyCtxt, effects: &ProgramEffects) -> CowScan {
    let mut origins: HashMap<Local, Vec<CowOrigin>> = HashMap::new();
    let mut sinks: Vec<(Local, CowSite)> = Vec::new();
    let mut inline_writes: Vec<(Local, CowSite)> = Vec::new();
    for (b, block) in body.blocks.iter().enumerate() {
        for (s, stmt) in block.stmts.iter().enumerate() {
            let site = CowSite { block: b, stmt: Some(s) };
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if !place.projection.is_empty() && !cow_store_stays_in_local(body, tcx, place) {
                // A store through a pointer writes the element it points at.
                sinks.push((place.local, site));
            }
            if !place.projection.is_empty() {
                continue;
            }
            match rvalue {
                Rvalue::Use(Operand::Copy(src)) | Rvalue::Ref { place: src, .. }
                    if src.projection.is_empty() =>
                {
                    origins.entry(place.local).or_default().push(CowOrigin::Copy(src.local));
                }
                // Any projection of a local - a field or element of an element
                // pointer, with or without a deref first - reads through it.
                Rvalue::Use(Operand::Copy(src)) | Rvalue::Ref { place: src, .. }
                    if !src.projection.is_empty() =>
                {
                    let origin = if cow_reads_through_index(body, tcx, src) {
                        CowOrigin::Element {
                            container: src.local,
                            site,
                            address: false,
                        }
                    } else {
                        CowOrigin::Through(src.local)
                    };
                    origins.entry(place.local).or_default().push(origin);
                }
                Rvalue::CallIntrinsic { name, args } => {
                    let mut notes = CowNotes {
                        body,
                        origins: &mut origins,
                        sinks: &mut sinks,
                        inline_writes: &mut inline_writes,
                    };
                    notes.call(name, args, site, Some(place.local));
                    if let Some(vec) = cow_released_element(body, tcx, name, args) {
                        sinks.push((vec, site));
                        inline_writes.push((vec, site));
                    }
                }
                _ => {}
            }
        }
        if let Terminator::Call { callee, args, destination, .. } = &block.terminator {
            let site = CowSite { block: b, stmt: None };
            if let Some(name) = cow_call_name(callee) {
                let dest = destination.projection.is_empty().then_some(destination.local);
                let mut notes = CowNotes {
                    body,
                    origins: &mut origins,
                    sinks: &mut sinks,
                    inline_writes: &mut inline_writes,
                };
                notes.call(name, args, site, dest);
            }
            // Program code takes a vector `&mut` parameter as holding its
            // buffer alone and writes what it reaches. A vector argument
            // crosses as its header whether the parameter is `&mut` or not, so
            // a vector the callee's summary does not show taken by value holds
            // its buffer alone at the call, and is a write path.
            let summary = match callee {
                Operand::FnRef { def, .. } => Some(effects.of_symbol(Some(*def), "", args.len())),
                Operand::Const(ConstValue::Str(name)) if is_gossamer_function_symbol(name) => {
                    Some(effects.of_symbol(None, name, args.len()))
                }
                Operand::Const(_) => None,
                Operand::Copy(_) => Some(None),
            };
            if let Some(summary) = summary {
                for (i, arg) in args.iter().enumerate() {
                    let lent = summary.as_ref().is_none_or(|s| s.param(i).lends);
                    let Some(l) = cow_operand_local(arg).filter(|_| lent) else {
                        continue;
                    };
                    let ty = body.locals[l.0 as usize].ty;
                    if cow_ty_is_vec(tcx, ty) {
                        sinks.push((l, site));
                        inline_writes.push((l, site));
                    } else if cow_ty_is_mut_ref(tcx, ty) {
                        // A `&mut` element the callee writes through reaches
                        // into the vectors it was read from.
                        sinks.push((l, site));
                    }
                }
            }
        }
    }
    CowScan {
        origins,
        sinks,
        inline_writes,
    }
}

/// The runtime call that makes a live iterator over the vector in argument 0.
const COW_ITERATOR_CTOR: &str = "gos_rt_lazy_iter_from_vec";

/// What a value read through copies, fields, and elements started from.
#[derive(Clone, PartialEq, Eq, Hash)]
enum CowRoot {
    Local(Local),
    Static(String),
}

/// Keeps a live iterator over a nested vector, `rows[1].iter()`, on the place
/// it was made from while the body also writes below `rows`.
///
/// The iterator walks the nested vector's header. When copies share the outer
/// buffer, the one that writes takes new headers for its elements, so the
/// outer vectors hold their buffers alone when the iterator is made, and a copy
/// made in this body takes its own elements at once rather than at a write.
fn keep_walked_rows_in_place(body: &mut Body, tcx: &TyCtxt, scan: &mut CowScan) {
    let mut walked: Vec<(Local, CowSite)> = Vec::new();
    for (b, block) in body.blocks.iter().enumerate() {
        let site = CowSite { block: b, stmt: None };
        if let Terminator::Call { callee, args, .. } = &block.terminator
            && cow_call_name(callee).is_some_and(|name| name.starts_with(COW_ITERATOR_CTOR))
            && let Some(vec) = args.first().and_then(cow_operand_local)
        {
            walked.push((vec, site));
        }
        for (s, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &stmt.kind
                && name.starts_with(COW_ITERATOR_CTOR)
                && let Some(vec) = args.first().and_then(cow_operand_local)
            {
                walked.push((vec, CowSite { block: b, stmt: Some(s) }));
            }
        }
    }
    walked.retain(|(vec, _)| cow_reads_an_element(&scan.origins, *vec));
    if walked.is_empty() {
        return;
    }
    let written: HashSet<CowRoot> = scan
        .sinks
        .iter()
        .chain(&scan.inline_writes)
        .flat_map(|(local, _)| cow_roots(body, &scan.origins, *local))
        .collect();
    walked.retain(|(vec, _)| {
        cow_roots(body, &scan.origins, *vec)
            .iter()
            .any(|root| written.contains(root))
    });
    if walked.is_empty() {
        return;
    }
    scan.sinks.extend(walked);
    detach_nested_copies(body, tcx);
}

/// Whether the value in `local` was read out of an element of a vector.
fn cow_reads_an_element(origins: &HashMap<Local, Vec<CowOrigin>>, local: Local) -> bool {
    let mut seen = HashSet::from([local]);
    let mut work = vec![local];
    while let Some(at) = work.pop() {
        for origin in origins.get(&at).into_iter().flatten() {
            match *origin {
                CowOrigin::Element { .. } => return true,
                CowOrigin::Copy(source) | CowOrigin::Through(source) => {
                    if seen.insert(source) {
                        work.push(source);
                    }
                }
            }
        }
    }
    false
}

/// The locals and statics the value in `local` was read out of.
fn cow_roots(
    body: &Body,
    origins: &HashMap<Local, Vec<CowOrigin>>,
    local: Local,
) -> HashSet<CowRoot> {
    cow_source_locals(origins, local)
        .into_iter()
        .map(|source| cow_root_of(body, source))
        .collect()
}

/// The locals the value in `local` was first read out of, which are read from
/// nothing themselves.
fn cow_source_locals(origins: &HashMap<Local, Vec<CowOrigin>>, local: Local) -> HashSet<Local> {
    let mut roots = HashSet::new();
    let mut seen = HashSet::from([local]);
    let mut work = vec![local];
    while let Some(at) = work.pop() {
        let from = origins.get(&at).map_or(&[][..], Vec::as_slice);
        if from.is_empty() {
            roots.insert(at);
        }
        for origin in from {
            let (CowOrigin::Element { container: source, .. }
            | CowOrigin::Copy(source)
            | CowOrigin::Through(source)) = *origin;
            if seen.insert(source) {
                work.push(source);
            }
        }
    }
    roots
}

/// `local` itself, or the static it was loaded from.
fn cow_root_of(body: &Body, local: Local) -> CowRoot {
    body.blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .find_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                place,
                rvalue: Rvalue::StaticLoad(cell),
            } if place.local == local && place.projection.is_empty() => {
                Some(CowRoot::Static(cell.symbol.clone()))
            }
            _ => None,
        })
        .unwrap_or(CowRoot::Local(local))
}

/// Gives each copy this body takes of a vector holding vectors its own
/// elements where it is made.
fn detach_nested_copies(body: &mut Body, tcx: &TyCtxt) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for b in 0..body.blocks.len() {
        let Terminator::Call {
            callee,
            destination,
            target: Some(target),
            ..
        } = &body.blocks[b].terminator
        else {
            continue;
        };
        let copy = destination.local;
        if !cow_call_name(callee).is_some_and(|name| {
            matches!(
                name,
                "gos_rt_vec_clone" | "gos_rt_vec_clone_field" | "gos_rt_vec_own_field"
            )
        }) || !destination.projection.is_empty()
            || !cow_elements_hold_vectors(tcx, body.locals[copy.0 as usize].ty)
        {
            continue;
        }
        let target = *target;
        let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let detach = BlockId(u32::try_from(body.blocks.len()).expect("block overflow"));
        let span = body.blocks[b].span;
        if let Terminator::Call { target, .. } = &mut body.blocks[b].terminator {
            *target = Some(detach);
        }
        body.blocks.push(BasicBlock {
            id: detach,
            stmts: Vec::new(),
            terminator: Terminator::Call {
                callee: Operand::Const(ConstValue::Str("gos_rt_vec_unshare_deep".to_string())),
                args: vec![Operand::Copy(Place::local(copy))],
                destination: Place::local(dest),
                target: Some(target),
            },
            span,
            terminator_span: None,
            terminator_inlined: crate::ir::InlineChain::default(),
        });
    }
}

/// Whether `ty` is a vector whose elements reach vectors of their own.
fn cow_elements_hold_vectors(tcx: &TyCtxt, ty: Ty) -> bool {
    match tcx.kind_of(ty) {
        TyKind::Vec(elem) | TyKind::Slice(elem) => {
            matches!(tcx.kind_of(*elem), TyKind::Vec(_) | TyKind::Slice(_))
                || !crate::lower::aggregate_rc_field_paths(tcx, *elem).is_empty()
        }
        _ => false,
    }
}

/// The vector whose element `name` releases before the element is replaced.
///
/// Copies may still use the old element through the shared buffer, so the
/// vector needs its own buffer before the release, not only before the store.
fn cow_released_element(body: &Body, tcx: &TyCtxt, name: &str, args: &[Operand]) -> Option<Local> {
    if !name.starts_with("gos_rt_option_slot_release") && name != "gos_rt_result_payload_release" {
        return None;
    }
    let Some(Operand::Copy(place)) = args.first() else {
        return None;
    };
    (matches!(place.projection.as_slice(), [crate::ir::Projection::Index(_)])
        && cow_ty_is_vec(tcx, body.locals[place.local.0 as usize].ty))
    .then_some(place.local)
}

/// Each site and the vectors given a buffer of their own just before it.
fn cow_unshare_sites(
    body: &Body,
    tcx: &TyCtxt,
    effects: &ProgramEffects,
    scan: CowScan,
) -> (BTreeMap<CowSite, Vec<Local>>, Vec<CowHoist>) {
    let CowScan {
        origins,
        sinks,
        inline_writes,
    } = scan;
    let loops = crate::preempt::natural_loops(body);
    let mut unshare_at: BTreeMap<CowSite, Vec<Local>> = BTreeMap::new();
    let mut seen: HashSet<(Local, CowSite)> = HashSet::new();
    let mut work = sinks;
    while let Some((local, site)) = work.pop() {
        // A loop keeps the address of the element it stands on in an integer,
        // so what an element read answers is followed whatever its type says.
        let element_address = origins
            .get(&local)
            .is_some_and(|from| from.iter().any(|o| matches!(o, CowOrigin::Element { address: true, .. })));
        if !seen.insert((local, site))
            || !(element_address || cow_ty_is_writable(tcx, body.locals[local.0 as usize].ty))
        {
            continue;
        }
        for origin in origins.get(&local).into_iter().flatten() {
            match *origin {
                CowOrigin::Element { container, site, .. } => {
                    let at = cow_hoisted_site(body, effects, &loops, &origins, container, site).unwrap_or(site);
                    unshare_at.entry(at).or_default().push(container);
                    work.push((container, site));
                }
                CowOrigin::Copy(src) | CowOrigin::Through(src) => work.push((src, site)),
            }
        }
    }
    // Data behind a `&` parameter is never written here, and other goroutines may
    // be reading it. Giving it a new buffer would be a write, so leave it alone.
    for vecs in unshare_at.values_mut() {
        vecs.retain(|&vec| !cow_reached_by_unwritable_reference(body, tcx, &origins, vec));
    }
    unshare_at.retain(|_, vecs| !vecs.is_empty());
    for (vec, site) in inline_writes {
        let at = cow_hoisted_site(body, effects, &loops, &origins, vec, site).unwrap_or(site);
        unshare_at.entry(at).or_default().push(vec);
    }
    let hoists = cow_drop_repeated_checks(body, tcx, effects, &origins, &mut unshare_at);
    (unshare_at, hoists)
}

/// Whether `vec` is only ever read from a `&` parameter, through fields and
/// elements.
/// Code that writes such a vector copies it first, and the copy does not count.
fn cow_reached_by_unwritable_reference(
    body: &Body,
    tcx: &TyCtxt,
    origins: &HashMap<Local, Vec<CowOrigin>>,
    vec: Local,
) -> bool {
    let mut seen = HashSet::from([vec]);
    let mut work = vec![vec];
    while let Some(local) = work.pop() {
        if (1..=body.arity).contains(&local.0) {
            let reference = matches!(
                tcx.kind_of(body.locals[local.0 as usize].ty),
                TyKind::Ref { mutability: gossamer_types::Mutbl::Not, .. }
            );
            if !reference {
                return false;
            }
            continue;
        }
        let from = origins.get(&local).map_or(&[][..], Vec::as_slice);
        if from.len() != cow_definitions(body, local) {
            return false;
        }
        for origin in from {
            let (CowOrigin::Element { container: source, .. }
            | CowOrigin::Copy(source)
            | CowOrigin::Through(source)) = *origin;
            if seen.insert(source) {
                work.push(source);
            }
        }
    }
    true
}

/// How many times `local` is assigned, not counting its initial zero.
fn cow_definitions(body: &Body, local: Local) -> usize {
    body.blocks
        .iter()
        .map(|block| {
            let stmts = block.stmts.iter().filter(|stmt| {
                matches!(&stmt.kind, StatementKind::Assign { place, rvalue }
                    if place.local == local
                        && place.projection.is_empty()
                        && !matches!(rvalue, Rvalue::Use(Operand::Const(_))))
            });
            let call = matches!(&block.terminator, Terminator::Call { destination, .. }
                if destination.local == local && destination.projection.is_empty());
            stmts.count() + usize::from(call)
        })
        .sum()
}

/// Where a vector a check names was read from, so that two reads of the same
/// place - `self.cells[y]` on every turn of a loop over `x` - count as one
/// vector: a local, a field path below another, or an element of another.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CowKey {
    Local(Local),
    Field(Box<CowKey>, Vec<Projection>),
    Elem(Box<CowKey>, CowIndex),
}

/// The index an element read takes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CowIndex {
    Local(Local),
    Const(i128),
}

/// How a local is defined, when one statement or call defines it.
#[derive(Clone)]
enum CowPlace {
    Field(Local, Vec<Projection>),
    Elem(Local, CowIndex),
}

impl CowKey {
    /// The locals this place is read through: reassigning one changes it.
    fn leaves(&self, out: &mut Vec<Local>) {
        match self {
            Self::Local(l) => out.push(*l),
            Self::Field(base, proj) => {
                base.leaves(out);
                // An index into a place is read through its local too.
                out.extend(proj.iter().filter_map(|p| match p {
                    Projection::Index(l) => Some(*l),
                    _ => None,
                }));
            }
            Self::Elem(base, index) => {
                base.leaves(out);
                if let CowIndex::Local(l) = index {
                    out.push(*l);
                }
            }
        }
    }

    /// Whether `inner` is this key or a place it is read through.
    fn reaches(&self, inner: &Self) -> bool {
        self == inner
            || match self {
                Self::Local(_) => false,
                Self::Field(base, _) | Self::Elem(base, _) => base.reaches(inner),
            }
    }
}

/// The single definition of each local that is a field or element read.
fn cow_places(body: &Body) -> HashMap<Local, CowPlace> {
    let mut defs: HashMap<Local, Option<CowPlace>> = HashMap::new();
    let mut note = |local: Local, place: Option<CowPlace>| {
        defs.entry(local)
            .and_modify(|d| *d = None)
            .or_insert(place);
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
            {
                let def = match rvalue {
                    // The zero a local starts at holds no vector a check names.
                    Rvalue::Use(Operand::Const(_)) => continue,
                    Rvalue::Use(Operand::Copy(src)) if !src.projection.is_empty() => {
                        Some(CowPlace::Field(src.local, src.projection.clone()))
                    }
                    _ => None,
                };
                note(place.local, def);
            }
        }
        if let Terminator::Call { callee, args, destination, .. } = &block.terminator
            && destination.projection.is_empty()
        {
            let def = match (cow_call_name(callee), args.as_slice()) {
                (Some(name), [container, index, ..]) if COW_ELEMENT_READS.contains(&name) => {
                    let index = match index {
                        Operand::Copy(p) if p.projection.is_empty() => Some(CowIndex::Local(p.local)),
                        Operand::Const(ConstValue::Int(n)) => Some(CowIndex::Const(*n)),
                        _ => None,
                    };
                    cow_operand_local(container)
                        .zip(index)
                        .map(|(c, i)| CowPlace::Elem(c, i))
                }
                _ => None,
            };
            note(destination.local, def);
        }
    }
    defs.into_iter().filter_map(|(l, d)| d.map(|d| (l, d))).collect()
}

fn cow_key(places: &HashMap<Local, CowPlace>, local: Local, depth: u32) -> CowKey {
    if depth > 8 {
        return CowKey::Local(local);
    }
    match places.get(&local) {
        Some(CowPlace::Field(base, proj)) => {
            CowKey::Field(Box::new(cow_key(places, *base, depth + 1)), proj.clone())
        }
        Some(CowPlace::Elem(container, index)) => {
            CowKey::Elem(Box::new(cow_key(places, *container, depth + 1)), index.clone())
        }
        None => CowKey::Local(local),
    }
}

/// Calls that read a vector without changing what any of its places holds.
fn cow_call_reads_places(name: &str) -> bool {
    COW_ELEMENT_READS.contains(&name)
        || matches!(name, "gos_rt_vec_len" | "gos_rt_len" | "gos_rt_vec_capacity")
}

/// The vector a runtime writer changes in place, when the call leaves it
/// holding its buffer alone: every such writer separates its target first,
/// and none hands the target's buffer to another header. A target the call
/// also takes as another argument is not one.
fn cow_in_place_target(name: &str, args: &[Operand]) -> Option<Local> {
    let writes_in_place = COW_VEC_WRITERS
        .iter()
        .any(|&(n, at)| n == name && at == 0)
        && !matches!(name, "gos_rt_vec_assign" | "gos_rt_vec_window");
    if !writes_in_place {
        return None;
    }
    let target = args.first().and_then(cow_operand_local)?;
    let again = args[1..].iter().any(|a| match a {
        Operand::Copy(place) => place.local == target,
        Operand::Const(_) | Operand::FnRef { .. } => false,
    });
    (!again).then_some(target)
}

/// Drops every check of a vector that already holds its buffer alone where
/// the check stands, and moves checks of places a loop leaves alone ahead of
/// the loop (see [`CowFlow`]).
fn cow_drop_repeated_checks(
    body: &Body,
    tcx: &TyCtxt,
    effects: &ProgramEffects,
    origins: &HashMap<Local, Vec<CowOrigin>>,
    unshare_at: &mut BTreeMap<CowSite, Vec<Local>>,
) -> Vec<CowHoist> {
    if unshare_at.is_empty() || body.blocks.is_empty() {
        return Vec::new();
    }
    let flow = CowFlow::new(body, tcx, effects, origins);
    flow.drop_known(unshare_at);
    flow.hoist(unshare_at)
}

/// A forward must-analysis over a body of which places hold a vector whose
/// buffer it holds alone (see [`CowKey`]).
///
/// A check makes its vector hold its buffer alone, and gives the vectors its
/// elements hold headers of their own, so it ends what was known of places
/// below it. Reassigning a local a place is read through ends what was known
/// of the place; a store ends what was known at or below the place it
/// writes. A runtime call that does more than read a vector ends what was
/// known of every place at, above, or below its arguments, and of any place a
/// call could share. A program function shares only what its summary says it
/// keeps, and replaces what lies below a vector it takes `&mut`. A `&mut`
/// vector parameter of a named function holds its buffer alone on entry,
/// which every caller's check before the call establishes.
struct CowFlow<'a> {
    body: &'a Body,
    effects: &'a ProgramEffects,
    origins: &'a HashMap<Local, Vec<CowOrigin>>,
    places: HashMap<Local, CowPlace>,
    keys: std::cell::RefCell<HashMap<Local, CowKey>>,
    derived: std::cell::RefCell<HashMap<Local, HashSet<Local>>>,
    entry: HashSet<CowKey>,
    preds: Vec<Vec<usize>>,
}

type CowState = HashSet<CowKey>;

impl<'a> CowFlow<'a> {
    fn new(
        body: &'a Body,
        tcx: &TyCtxt,
        effects: &'a ProgramEffects,
        origins: &'a HashMap<Local, Vec<CowOrigin>>,
    ) -> Self {
        let n = body.blocks.len();
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (b, block) in body.blocks.iter().enumerate() {
            for s in crate::preempt::successors(&block.terminator) {
                if let Some(into) = preds.get_mut(s) {
                    into.push(b);
                }
            }
        }
        // Program code is the only caller of a named function, and checks
        // every vector it hands one. A closure may be called by the runtime
        // with a vector stored where copies share it, so it starts knowing
        // nothing.
        let named = !body.name.starts_with("__closure");
        let entry = (1..=body.arity)
            .map(Local)
            .filter(|l| named && cow_ty_is_mut_vec(tcx, body.locals[l.0 as usize].ty))
            .map(CowKey::Local)
            .collect();
        Self {
            body,
            effects,
            origins,
            places: cow_places(body),
            keys: std::cell::RefCell::default(),
            derived: std::cell::RefCell::default(),
            entry,
            preds,
        }
    }

    fn key(&self, l: Local) -> CowKey {
        self.keys
            .borrow_mut()
            .entry(l)
            .or_insert_with(|| cow_key(&self.places, l, 0))
            .clone()
    }

    /// The locals holding any vector a place is read through, or a value read
    /// out of one.
    fn derived_for(&self, k: &CowKey) -> HashSet<Local> {
        let mut leaves = Vec::new();
        k.leaves(&mut leaves);
        let mut memo = self.derived.borrow_mut();
        let mut out = HashSet::new();
        for l in leaves {
            out.extend(
                memo.entry(l)
                    .or_insert_with(|| cow_derived_locals(self.origins, l))
                    .iter()
                    .copied(),
            );
        }
        out
    }

    /// Ends what was known of every place read through `local`.
    fn kill_leaf(state: &mut CowState, local: Local) {
        state.retain(|k| {
            let mut leaves = Vec::new();
            k.leaves(&mut leaves);
            !leaves.contains(&local)
        });
    }

    /// Ends what was known of every place at, above, or below `locals`, or
    /// read through one.
    fn kill_mentions(&self, state: &mut CowState, locals: &[Local]) {
        let mentioned: Vec<CowKey> = locals.iter().map(|&l| self.key(l)).collect();
        state.retain(|k| {
            let mut leaves = Vec::new();
            k.leaves(&mut leaves);
            !locals.iter().any(|l| leaves.contains(l))
                && !mentioned.iter().any(|m| k.reaches(m) || m.reaches(k))
        });
    }

    /// What a runtime call that does more than read ends of what is known:
    /// every place at, above, or below its arguments. A writer changing a
    /// vector in place changes only what lies below it: separating its target
    /// gives the target a buffer of its own, which leaves the target holding
    /// its buffer alone if it did and the buffer holding the target as it was.
    fn step_runtime_call(&self, state: &mut CowState, name: &str, args: &[Operand]) {
        let Some(target) = cow_in_place_target(name, args) else {
            let locals: Vec<Local> = args.iter().filter_map(cow_operand_local).collect();
            self.kill_mentions(state, &locals);
            return;
        };
        let others: Vec<Local> = args[1..].iter().filter_map(cow_operand_local).collect();
        self.kill_mentions(state, &others);
        let target_key = self.key(target);
        state.retain(|k| k == &target_key || !k.reaches(&target_key));
    }

    fn step_stmt(&self, state: &mut CowState, stmt: &Statement) {
        match &stmt.kind {
            StatementKind::Assign { place, rvalue } => {
                if place.projection.is_empty() {
                    // A local whose one definition reads a place leaves that
                    // place as it was; any other local is keyed by itself.
                    Self::kill_leaf(state, place.local);
                } else {
                    // A store through a local changes what lies at or below
                    // the place it writes; the vector holding that place keeps
                    // its buffer as it was.
                    let written = self.key(place.local);
                    Self::kill_leaf(state, place.local);
                    state.retain(|k| !k.reaches(&written));
                }
                if let Rvalue::CallIntrinsic { name, args } = rvalue
                    && !cow_call_reads_places(name)
                {
                    self.step_runtime_call(state, name, args);
                    state.retain(|k| !cow_intrinsic_may_share(name, args, &self.derived_for(k)));
                }
            }
            StatementKind::Nop | StatementKind::StorageLive(_) | StatementKind::StorageDead(_) => {}
            _ => state.clear(),
        }
    }

    fn step_term(&self, state: &mut CowState, terminator: &Terminator) {
        let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = terminator
        else {
            return;
        };
        // The answer's local, as a plain assignment's.
        Self::kill_leaf(state, destination.local);
        if cow_call_name(callee).is_some_and(cow_call_reads_places) {
            return;
        }
        let program = match callee {
            Operand::FnRef { .. } => true,
            Operand::Const(ConstValue::Str(name)) => is_gossamer_function_symbol(name),
            Operand::Const(_) | Operand::Copy(_) => false,
        };
        if !program {
            self.step_runtime_call(state, cow_call_name(callee).unwrap_or(""), args);
            // A copy of the struct holding a vector names the vector too, so a
            // call sharing it through that copy shares this place's buffer.
            state.retain(|k| !cow_call_may_share(self.effects, callee, args, &self.derived_for(k)));
            return;
        }
        state.retain(|k| !cow_call_may_share(self.effects, callee, args, &self.derived_for(k)));
        // What a lent vector holds the callee may replace.
        let summary = match callee {
            Operand::FnRef { def, .. } => self.effects.of_symbol(Some(*def), "", args.len()),
            Operand::Const(ConstValue::Str(name)) => {
                self.effects.of_symbol(None, name, args.len())
            }
            Operand::Const(_) | Operand::Copy(_) => None,
        };
        for (i, arg) in args.iter().enumerate() {
            let lent = summary.as_ref().is_none_or(|s| s.param(i).lends);
            if lent && let Some(a) = cow_operand_local(arg) {
                let lent_key = self.key(a);
                state.retain(|k| k == &lent_key || !k.reaches(&lent_key));
            }
        }
    }

    /// Applies the checks at `site`: with `drop`, first strips those of a
    /// vector already alone.
    fn apply_checks(
        &self,
        state: &mut CowState,
        sites: &mut BTreeMap<CowSite, Vec<Local>>,
        site: CowSite,
        drop: bool,
    ) {
        let Some(vecs) = sites.get_mut(&site) else {
            return;
        };
        if drop {
            vecs.retain(|&v| !state.contains(&self.key(v)));
        }
        for &v in vecs.iter() {
            let k = self.key(v);
            state.retain(|other| other == &k || !other.reaches(&k));
            state.insert(k);
        }
    }

    /// Walks block `b` from `state`, answering the state at its end.
    fn walk(
        &self,
        b: usize,
        mut state: CowState,
        sites: &mut BTreeMap<CowSite, Vec<Local>>,
        drop: bool,
    ) -> CowState {
        let block = &self.body.blocks[b];
        for (i, stmt) in block.stmts.iter().enumerate() {
            self.apply_checks(&mut state, sites, CowSite { block: b, stmt: Some(i) }, drop);
            self.step_stmt(&mut state, stmt);
        }
        self.apply_checks(&mut state, sites, CowSite { block: b, stmt: None }, drop);
        self.step_term(&mut state, &block.terminator);
        state
    }

    /// The state entering block `b`: what every predecessor's end agrees on,
    /// treating a predecessor not yet reached as agreeing with anything when
    /// `optimistic`, and as knowing nothing otherwise.
    fn entering(
        &self,
        b: usize,
        out: &[Option<CowState>],
        top: &CowState,
        optimistic: bool,
    ) -> CowState {
        let mut state = if b == 0 {
            self.entry.clone()
        } else if self.preds[b].is_empty() {
            CowState::new()
        } else {
            top.clone()
        };
        for &p in &self.preds[b] {
            match &out[p] {
                Some(from) => state.retain(|k| from.contains(k)),
                None if optimistic => {}
                None => state.clear(),
            }
        }
        state
    }

    /// Strips every check of a vector known alone where it stands.
    fn drop_known(&self, sites: &mut BTreeMap<CowSite, Vec<Local>>) {
        let top: CowState = sites
            .values()
            .flatten()
            .map(|&l| self.key(l))
            .chain(self.entry.iter().cloned())
            .collect();
        let n = self.body.blocks.len();
        let mut out: Vec<Option<CowState>> = vec![None; n];
        let mut scratch = sites.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for b in 0..n {
                let reached = b == 0
                    || self.preds[b].is_empty()
                    || self.preds[b].iter().any(|&p| out[p].is_some());
                if !reached {
                    continue;
                }
                let state = self.entering(b, &out, &top, true);
                let end = self.walk(b, state, &mut scratch, false);
                if out[b].as_ref() != Some(&end) {
                    out[b] = Some(end);
                    changed = true;
                }
            }
        }
        for b in 0..n {
            let state = self.entering(b, &out, &top, false);
            let _ = self.walk(b, state, sites, true);
        }
        sites.retain(|_, vecs| !vecs.is_empty());
    }

    /// Whether nothing in the loop of `blocks` changes or could share the
    /// vector at `k`.
    fn invariant(&self, blocks: &BTreeSet<usize>, k: &CowKey) -> bool {
        blocks.iter().all(|&b| {
            let mut probe: CowState = HashSet::from([k.clone()]);
            for stmt in &self.body.blocks[b].stmts {
                self.step_stmt(&mut probe, stmt);
            }
            self.step_term(&mut probe, &self.body.blocks[b].terminator);
            probe.contains(k)
        })
    }

    /// The type of a local holding the vector at `want`, for a hoisted read
    /// of it.
    fn ty_of(&self, want: &CowKey) -> Option<Ty> {
        (0..self.body.locals.len())
            .map(|i| Local(u32::try_from(i).unwrap_or(u32::MAX)))
            .find(|&l| &self.key(l) == want)
            .map(|l| self.body.locals[l.0 as usize].ty)
    }

    /// Moves each check inside a loop of a place nothing in the loop changes
    /// or could share ahead of the loop, as the reads of the place would be:
    /// ahead of the outermost loop around it that leaves the place alone.
    /// Outer places go first, so a container is checked before the elements
    /// read out of it.
    fn hoist(&self, sites: &mut BTreeMap<CowSite, Vec<Local>>) -> Vec<CowHoist> {
        let loops = crate::preempt::natural_loops(self.body);
        let mut hoists: Vec<CowHoist> = Vec::new();
        let mut candidates: Vec<(CowSite, Local, CowKey)> = sites
            .iter()
            .flat_map(|(&site, vecs)| vecs.iter().map(move |&v| (site, v)))
            .map(|(site, v)| (site, v, self.key(v)))
            .collect();
        candidates.sort_by_key(|(_, _, k)| cow_key_depth(k));
        for (site, v, k) in candidates {
            let Some(actions) = cow_hoist_actions(&k, &|want| self.ty_of(want)) else {
                continue;
            };
            let Some(entry) = self.hoist_target(&loops, sites, site, &k) else {
                continue;
            };
            if let Some(vecs) = sites.get_mut(&site) {
                vecs.retain(|&w| w != v);
            }
            match hoists.iter_mut().find(|h| h.block == entry) {
                Some(h) => {
                    for a in actions {
                        if !h.actions.contains(&a) {
                            h.actions.push(a);
                        }
                    }
                }
                None => hoists.push(CowHoist {
                    block: entry,
                    actions,
                }),
            }
        }
        sites.retain(|_, vecs| !vecs.is_empty());
        hoists
    }

    /// The block ahead of the outermost loop around `site` that leaves the
    /// place at `k` alone, which a check of it there can run at the end of.
    fn hoist_target(
        &self,
        loops: &[(usize, BTreeSet<usize>)],
        sites: &BTreeMap<CowSite, Vec<Local>>,
        site: CowSite,
        k: &CowKey,
    ) -> Option<usize> {
        let mut around: Vec<&(usize, BTreeSet<usize>)> =
            loops.iter().filter(|(_, blocks)| blocks.contains(&site.block)).collect();
        // Loops around one block nest, so the smaller lies inside the larger.
        around.sort_by_key(|(_, blocks)| blocks.len());
        let mut target = None;
        for (header, blocks) in around {
            // A check still in the loop of a place this one is read through
            // gives its elements new headers on every turn.
            let below_a_check = sites.iter().any(|(s, vecs)| {
                blocks.contains(&s.block)
                    && vecs.iter().any(|&w| {
                        let wk = self.key(w);
                        &wk != k && k.reaches(&wk)
                    })
            });
            if below_a_check || !self.invariant(blocks, k) {
                break;
            }
            if let Some(entry) = cow_loop_entry(self.body, *header, blocks) {
                target = Some(entry);
            }
        }
        target
    }
}

/// The one block outside the loop of `blocks` that enters it at `header`,
/// when it hands straight to the loop: a call ending it could share a vector
/// again after a check joins its end.
fn cow_loop_entry(body: &Body, header: usize, blocks: &BTreeSet<usize>) -> Option<usize> {
    let mut entries = body.blocks.iter().enumerate().filter(|(b, block)| {
        !blocks.contains(b) && crate::preempt::successors(&block.terminator).contains(&header)
    });
    let (entry, entering) = entries.next()?;
    if entries.next().is_some() || !matches!(entering.terminator, Terminator::Goto { .. }) {
        return None;
    }
    Some(entry)
}

/// Checks run ahead of a loop: each its own place read, then the check.
struct CowHoist {
    block: usize,
    actions: Vec<CowHoistAction>,
}

#[derive(Clone, PartialEq, Eq)]
enum CowHoistAction {
    /// Check the vector at a place, of the type given: a local, or a field
    /// path below one.
    Unshare(Place, Ty),
    /// Check element `index` of the vector at a place, a nested vector the
    /// runtime reads in bounds.
    UnshareAt(Place, Operand),
}

fn cow_key_depth(k: &CowKey) -> usize {
    match k {
        CowKey::Local(_) => 0,
        CowKey::Field(base, _) | CowKey::Elem(base, _) => 1 + cow_key_depth(base),
    }
}

/// The place reads and checks that give the vector a key names a buffer of
/// its own ahead of a loop, outermost first, when every read is one that
/// cannot fault: a field path below a local, and an element read the
/// runtime bounds-checks.
fn cow_hoist_actions(
    k: &CowKey,
    ty_of: &dyn Fn(&CowKey) -> Option<Ty>,
) -> Option<Vec<CowHoistAction>> {
    let fields_only = |proj: &[Projection]| {
        proj.iter().all(|p| matches!(p, Projection::Field(_) | Projection::Deref))
    };
    match k {
        CowKey::Local(l) => Some(vec![CowHoistAction::Unshare(Place::local(*l), ty_of(k)?)]),
        CowKey::Field(base, proj) => {
            let CowKey::Local(b) = **base else { return None };
            match proj.split_last() {
                Some((Projection::Index(i), prefix)) if fields_only(prefix) => {
                    let container = Place { local: b, projection: prefix.to_vec() };
                    let container_ty = ty_of(&CowKey::Field(base.clone(), prefix.to_vec()))?;
                    Some(vec![
                        CowHoistAction::Unshare(container.clone(), container_ty),
                        CowHoistAction::UnshareAt(container, Operand::Copy(Place::local(*i))),
                    ])
                }
                _ if fields_only(proj) => Some(vec![CowHoistAction::Unshare(
                    Place {
                        local: b,
                        projection: proj.clone(),
                    },
                    ty_of(k)?,
                )]),
                _ => None,
            }
        }
        CowKey::Elem(base, index) => {
            let container = match &**base {
                CowKey::Local(b) => Place::local(*b),
                CowKey::Field(inner, proj) => {
                    let CowKey::Local(b) = **inner else { return None };
                    if !fields_only(proj) {
                        return None;
                    }
                    Place { local: b, projection: proj.clone() }
                }
                CowKey::Elem(..) => return None,
            };
            let index = match index {
                CowIndex::Local(l) => Operand::Copy(Place::local(*l)),
                CowIndex::Const(n) => Operand::Const(ConstValue::Int(*n)),
            };
            Some(vec![
                CowHoistAction::Unshare(container.clone(), ty_of(base)?),
                CowHoistAction::UnshareAt(container, index),
            ])
        }
    }
}

fn cow_insert_unshares(body: &mut Body, tcx: &TyCtxt, sites: BTreeMap<CowSite, Vec<Local>>) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    // Later sites first, so the indices of earlier ones stay put.
    for (site, vecs) in sites.into_iter().rev() {
        let mut uniq: Vec<Local> = Vec::new();
        for v in vecs {
            if !uniq.contains(&v) {
                uniq.push(v);
            }
        }
        let span = body.span;
        let calls: Vec<Statement> = uniq
            .into_iter()
            .map(|v| {
                let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
                body.locals.push(LocalDecl {
                    ty: unit_ty,
                    debug_name: None,
                    mutable: false,
                    region: false,
                });
                Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(dest),
                        rvalue: Rvalue::CallIntrinsic {
                            name: COW_UNSHARE,
                            args: vec![Operand::Copy(Place::local(v))],
                        },
                    },
                    span,
                    inlined: crate::ir::InlineChain::default(),
                }
            })
            .collect();
        let stmts = &mut body.blocks[site.block].stmts;
        let at = site.stmt.unwrap_or(stmts.len());
        stmts.splice(at..at, calls);
    }
}

/// Runs each hoisted check at the end of the block that enters its loop:
/// the place read into a local, then the check; an element check is a call
/// the block ends with, before it goes on to the loop.
fn cow_apply_hoists(body: &mut Body, tcx: &TyCtxt, hoists: Vec<CowHoist>) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let span = body.span;
    let fresh = |body: &mut Body, ty: Ty| {
        let l = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        l
    };
    let stmt = |kind: StatementKind| Statement {
        kind,
        span,
        inlined: crate::ir::InlineChain::default(),
    };
    for hoist in hoists {
        let mut read: Vec<(Place, Local)> = Vec::new();
        let mut current = hoist.block;
        for action in hoist.actions {
            match action {
                CowHoistAction::Unshare(place, ty) => {
                    let v = if place.projection.is_empty() {
                        place.local
                    } else {
                        let v = fresh(body, ty);
                        body.blocks[current].stmts.push(stmt(StatementKind::Assign {
                            place: Place::local(v),
                            rvalue: Rvalue::Use(Operand::Copy(place.clone())),
                        }));
                        v
                    };
                    read.push((place, v));
                    let dest = fresh(body, unit_ty);
                    body.blocks[current].stmts.push(stmt(StatementKind::Assign {
                        place: Place::local(dest),
                        rvalue: Rvalue::CallIntrinsic {
                            name: COW_UNSHARE,
                            args: vec![Operand::Copy(Place::local(v))],
                        },
                    }));
                }
                CowHoistAction::UnshareAt(place, index) => {
                    let Some(&(_, container)) = read.iter().find(|(p, _)| *p == place) else {
                        continue;
                    };
                    let next = BlockId(u32::try_from(body.blocks.len()).expect("block overflow"));
                    let goto = std::mem::replace(
                        &mut body.blocks[current].terminator,
                        Terminator::Goto { target: next },
                    );
                    let dest = fresh(body, unit_ty);
                    body.blocks[current].terminator = Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_unshare_at".to_string())),
                        args: vec![Operand::Copy(Place::local(container)), index],
                        destination: Place::local(dest),
                        target: Some(next),
                    };
                    let block_span = body.blocks[current].span;
                    body.blocks.push(BasicBlock {
                        id: next,
                        stmts: Vec::new(),
                        terminator: goto,
                        span: block_span,
                        terminator_span: None,
                        terminator_inlined: crate::ir::InlineChain::default(),
                    });
                    current = next.0 as usize;
                }
            }
        }
    }
}

/// What a scan of a body's calls records.
struct CowNotes<'a> {
    body: &'a Body,
    origins: &'a mut HashMap<Local, Vec<CowOrigin>>,
    sinks: &'a mut Vec<(Local, CowSite)>,
    inline_writes: &'a mut Vec<(Local, CowSite)>,
}

/// Drop-pass calls on a struct held by value. They only update the children's
/// reference counts or clear the struct's own fields, so they do not write the
/// vector it was copied from.
const COW_OWN_COPY_WALKS: &[&str] = &[
    "gos_rt_aggr_release_children",
    "gos_rt_aggr_retain_children",
    "gos_rt_aggr_zero_guarded",
];

/// Whether the runtime call `name` only reads what its arguments reach: a
/// query, a rendering, a copy, or a count change on the value itself. A call
/// not known to be one of these is taken to write, which costs a check and
/// never a wrong answer.
fn cow_call_only_reads(name: &str) -> bool {
    const READ_SUFFIXES: &[&str] = &[
        "_len", "_capacity", "_is_empty", "_contains", "_eq", "_first", "_last", "_peek", "_free",
        "_retain", "_release", "_clone", "_clone_field", "_own_field", "_keys", "_values",
    ];
    const READ_PARTS: &[&str] = &[
        "_get", "_contains_", "_index_of", "_count_of", "_binary_search", "_format", "_join",
        "_to_string", "_iter", "_slice", "_hash", "_cmp", "_mark_shared", "_desc_cmp",
    ];
    COW_ELEMENT_READS.contains(&name)
        || name == COW_UNSHARE
        || name.starts_with("gos_rt_str_")
        || name.starts_with("gos_rt_fmt")
        || name.starts_with("gos_rt_print")
        // A JSON writer step copies the text of what it is handed.
        || name.starts_with("gos_rt_serde_wr_")
        || matches!(
            name,
            "__concat"
                | "__debug"
                | "println"
                | "print"
                | "eprintln"
                | "eprint"
                | "format"
                | "gos_rt_panic_oob"
                | "gos_enum_tag"
                | "gos_fn_addr"
                | "gos_rt_result_disc"
                | COW_PAYLOAD_READ
        )
        || COW_OWN_COPY_WALKS.contains(&name)
        || READ_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || READ_PARTS.iter().any(|part| name.contains(part))
}

/// Whether `ty` is a `&mut` reference.
fn cow_ty_is_mut_ref(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(
        tcx.kind_of(ty),
        TyKind::Ref { mutability: gossamer_types::Mutbl::Mut, .. }
    )
}

/// Whether `ty` is a `&mut` vector or slice.
fn cow_ty_is_mut_vec(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(
        tcx.kind_of(ty),
        TyKind::Ref { mutability: gossamer_types::Mutbl::Mut, inner }
            if matches!(tcx.kind_of(*inner), TyKind::Vec(_) | TyKind::Slice(_))
    )
}

/// Whether `ty` is a vector or slice, or a reference to one.
fn cow_ty_is_vec(tcx: &TyCtxt, ty: Ty) -> bool {
    match tcx.kind_of(ty) {
        TyKind::Vec(_) | TyKind::Slice(_) => true,
        TyKind::Ref { inner, .. } => {
            matches!(tcx.kind_of(*inner), TyKind::Vec(_) | TyKind::Slice(_))
        }
        _ => false,
    }
}

/// Whether a store to `place` writes only the slots of a struct, tuple, or
/// array the function holds by value in a local of its own: field steps from a
/// local that is neither the return place nor a parameter, whose slots may be
/// the caller's, each through an aggregate held inline in the one above it.
/// Such a local is a copy, so its source is untouched.
fn cow_store_stays_in_local(body: &Body, tcx: &TyCtxt, place: &Place) -> bool {
    let inline = |ty: Ty| match tcx.kind_of(ty) {
        TyKind::Tuple(_) | TyKind::Array { .. } => true,
        TyKind::Adt { def, .. } => {
            def.local < u32::MAX - 16
                && !tcx.is_drop_type(*def)
                && tcx.struct_field_tys(*def).is_some()
        }
        _ => false,
    };
    let own_local = place.local.0 > body.arity;
    own_local
        && place.projection.iter().enumerate().all(|(step, proj)| {
            let holder = Place {
                local: place.local,
                projection: place.projection[..step].to_vec(),
            };
            matches!(proj, Projection::Field(_))
                && crate::uniqueness::place_ty(tcx, body, &holder).is_some_and(inline)
        })
}

/// Whether a value of `ty` can be written in place: a container or an
/// aggregate that may hold one. Scalars, `String`s, and functions cannot.
fn cow_ty_is_writable(tcx: &TyCtxt, ty: Ty) -> bool {
    // A counted handle (a `MutexCell`, a lock, a socket, a drop type) is one
    // shared value: a buffer of its own holds a share of the same handle, so
    // it changes nothing a write through the handle reaches.
    if tcx.is_managed_handle(ty)
        || matches!(tcx.kind_of(ty), TyKind::Adt { def, .. } if tcx.is_drop_type(*def))
    {
        return false;
    }
    // A function value is a pointer to one closure whichever buffer holds
    // it: a buffer of its own still holds that closure, so it changes
    // nothing a write through the value reaches.
    !matches!(
        tcx.kind_of(ty),
        TyKind::Int(_)
            | TyKind::Float(_)
            | TyKind::Bool
            | TyKind::Char
            | TyKind::String
            | TyKind::Never
            | TyKind::Error
            | TyKind::FnDef { .. }
            | TyKind::FnPtr(_)
            | TyKind::FnTrait(_)
            | TyKind::Closure { .. }
    )
}

/// Whether `body` only reads the vector `vec` names: it is handed to calls that
/// read, copy, count, or free it, and never moved, stored, or returned.
fn cow_only_read(body: &Body, vec: Local) -> bool {
    let reads = |name: Option<&str>, args: &[Operand]| {
        let handed_whole = args
            .iter()
            .filter(|arg| matches!(arg, Operand::Copy(place) if place.local == vec))
            .all(|arg| cow_operand_local(arg).is_some());
        handed_whole
            && name.is_some_and(|name| {
                COW_ELEMENT_READS.contains(&name)
                    || matches!(
                        name,
                        "gos_rt_len"
                            | "gos_rt_vec_capacity"
                            | "gos_rt_vec_clone"
                            | "gos_rt_vec_clone_field"
                            // Copies a vector anyone else holds.
                            | "gos_rt_vec_own_field"
                            | "gos_rt_vec_free"
                            | "gos_rt_vec_is_empty"
                            | "gos_rt_vec_len"
                            | "gos_rt_vec_retain"
                    )
            })
    };
    body.blocks.iter().all(|block| {
        block.stmts.iter().all(|stmt| {
            if !crate::opt::stmt_mentions_local(stmt, vec) {
                return true;
            }
            match &stmt.kind {
                StatementKind::Assign { place, rvalue } if place.local == vec => {
                    // Where the vector comes from is the origins' business.
                    place.projection.is_empty()
                        && match rvalue {
                            Rvalue::Use(Operand::Copy(from)) => from.local != vec,
                            Rvalue::Use(_) => true,
                            _ => false,
                        }
                }
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    place,
                } => place.projection.is_empty() && reads(Some(name), args),
                StatementKind::Assign {
                    rvalue: Rvalue::Len(_),
                    ..
                } => true,
                _ => false,
            }
        }) && (!crate::opt::term_mentions_local(&block.terminator, vec)
            || matches!(&block.terminator, Terminator::Call { callee, args, destination, .. }
                if destination.local != vec && reads(cow_call_name(callee), args)))
    })
}

impl CowNotes<'_> {
    fn call(&mut self, name: &str, args: &[Operand], site: CowSite, dest: Option<Local>) {
        // A call not known to only read may write what any argument reaches.
        // A retain takes a nested vector out of its parent for an owner of its
        // own, which needs the header the parent's buffer holds alone, as a
        // write does. A vector retained only while it is read has no such owner.
        // A program function is judged by its summary (see `cow_scan`).
        if (!cow_call_only_reads(name) && !is_gossamer_function_symbol(name))
            || (name == "gos_rt_vec_retain"
                && !args
                    .first()
                    .and_then(cow_operand_local)
                    .is_some_and(|vec| cow_only_read(self.body, vec)))
        {
            // These calls only read the element passed to them.
            let written = COW_ELEMENT_WRITERS.contains(&name).then_some(1);
            self.sinks.extend(
                args.iter()
                    .take(written.unwrap_or(args.len()))
                    .filter_map(cow_operand_local)
                    .map(|l| (l, site)),
            );
        }
        if COW_ELEMENT_READS.contains(&name)
            && let (Some(dest), Some(container)) = (dest, args.first().and_then(cow_operand_local))
        {
            self.origins
                .entry(dest)
                .or_default()
                .push(CowOrigin::Element {
                    container,
                    site,
                    address: name.starts_with("gos_rt_vec_get_ptr"),
                });
        }
        // A word read through a pointer, such as a field of the element a
        // loop stands on, or the payload of a carrier stored in the element.
        if (name == COW_PAYLOAD_READ
            || matches!(name, "gos_load" | "gos_enum_load" | "gos_enum_word_addr"))
            && let (Some(dest), Some(cell)) = (dest, args.first().and_then(cow_operand_local))
        {
            self.origins
                .entry(dest)
                .or_default()
                .push(CowOrigin::Through(cell));
        }
        // A tagged enum pointer is the payload pointer with the variant in its
        // low bits.
        if name == "gos_enum_tag"
            && let (Some(dest), Some(payload)) = (dest, args.first().and_then(cow_operand_local))
        {
            self.origins
                .entry(dest)
                .or_default()
                .push(CowOrigin::Copy(payload));
        }
        if let Some(&(_, at)) = COW_VEC_WRITERS.iter().find(|(n, _)| *n == name)
            && let Some(vec) = args.get(at).and_then(cow_operand_local)
        {
            self.sinks.push((vec, site));
        }
        if COW_INLINE_WRITERS.contains(&name)
            && let Some(vec) = args.first().and_then(cow_operand_local)
        {
            self.inline_writes.push((vec, site));
        }
    }
}

/// Calls a loop may make without sharing a vector it writes: element reads
/// and writes, lengths, and the checks the bounds proofs left.
fn cow_call_keeps_buffers(name: &str) -> bool {
    // A call that only reads shares nothing, unless what it answers is a copy
    // of a vector or a walk over one, which may share the buffer.
    let copies = name.contains("_clone")
        || name.contains("_own_field")
        || name.contains("_slice")
        || name.contains("_iter")
        || name.contains("_share");
    (cow_call_only_reads(name) && !copies)
        || name == "gos_rt_len"
        || COW_INLINE_WRITERS.contains(&name)
        || COW_ELEMENT_READS.contains(&name)
        || name == COW_UNSHARE
        || matches!(
            name,
            "gos_rt_vec_push_owned"
                | "gos_rt_vec_len"
                | "gos_rt_vec_capacity"
                | "gos_rt_heap_i64_get"
                | "gos_rt_heap_i64_set"
                | "gos_rt_heap_u8_get"
                | "gos_rt_heap_u8_set"
                | "gos_rt_panic_oob"
        )
}

/// The locals holding `vec` or a value read out of it.
fn cow_derived_locals(origins: &HashMap<Local, Vec<CowOrigin>>, vec: Local) -> HashSet<Local> {
    let mut derived: HashSet<Local> = HashSet::from([vec]);
    loop {
        let before = derived.len();
        for (&local, from) in origins {
            let reaches = from.iter().any(|origin| match *origin {
                CowOrigin::Element { container, .. } => derived.contains(&container),
                CowOrigin::Copy(src) | CowOrigin::Through(src) => derived.contains(&src),
            });
            if reaches {
                derived.insert(local);
            }
        }
        if derived.len() == before {
            return derived;
        }
    }
}

/// Whether a call can share `vec`'s buffer: one through a closure value,
/// which may hold the vector, or one handed the vector or a value read out
/// of it, unless the callee is known to keep buffers as they are - a runtime
/// call that does, or a program function whose summary says it keeps no
/// share of those arguments once it returns.
fn cow_call_may_share(
    effects: &ProgramEffects,
    callee: &Operand,
    args: &[Operand],
    derived: &HashSet<Local>,
) -> bool {
    let positions: Vec<usize> = args
        .iter()
        .enumerate()
        .filter(|(_, a)| cow_operand_base(a).is_some_and(|l| derived.contains(&l)))
        .map(|(i, _)| i)
        .collect();
    let (def, symbol) = match callee {
        Operand::FnRef { def, .. } => (Some(*def), String::new()),
        Operand::Const(ConstValue::Str(name)) if cow_call_keeps_buffers(name) => return false,
        Operand::Const(ConstValue::Str(name)) if is_gossamer_function_symbol(name) => {
            (None, name.clone())
        }
        Operand::Const(_) => return !positions.is_empty(),
        Operand::Copy(_) => return true,
    };
    if positions.is_empty() {
        return false;
    }
    match effects.of_symbol(def, &symbol, args.len()) {
        Some(summary) => {
            summary.escapes || positions.iter().any(|&i| summary.param(i).retains)
        }
        None => true,
    }
}

/// [`cow_call_may_share`] for a statement's runtime call.
fn cow_intrinsic_may_share(name: &str, args: &[Operand], derived: &HashSet<Local>) -> bool {
    !cow_call_keeps_buffers(name)
        && args
            .iter()
            .filter_map(cow_operand_base)
            .any(|l| derived.contains(&l))
}

/// The site before the innermost loop around `site` where `vec` can be given
/// its own buffer once: the end of the loop's one entering block, when
/// nothing in the loop assigns `vec` or makes a call that could share it.
fn cow_hoisted_site(
    body: &Body,
    effects: &ProgramEffects,
    loops: &[crate::preempt::NaturalLoop],
    origins: &HashMap<Local, Vec<CowOrigin>>,
    vec: Local,
    site: CowSite,
) -> Option<CowSite> {
    let (header, blocks) = loops
        .iter()
        .filter(|(_, blocks)| blocks.contains(&site.block))
        .min_by_key(|(_, blocks)| blocks.len())?;
    // Everything read out of the struct or vector `vec` was read out of may name
    // `vec`'s buffer as well.
    let derived: HashSet<Local> = cow_source_locals(origins, vec)
        .into_iter()
        .flat_map(|root| cow_derived_locals(origins, root))
        .collect();
    for &b in blocks {
        let block = &body.blocks[b];
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign { place, rvalue } => {
                    if place.local == vec {
                        return None;
                    }
                    if let Rvalue::CallIntrinsic { name, args } = rvalue
                        && cow_intrinsic_may_share(name, args, &derived)
                    {
                        return None;
                    }
                }
                StatementKind::Nop
                | StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_)
                | StatementKind::SetDiscriminant { .. } => {}
                _ => return None,
            }
        }
        if let Terminator::Call { callee, args, destination, .. } = &block.terminator
            && (destination.local == vec || cow_call_may_share(effects, callee, args, &derived))
        {
            return None;
        }
    }
    // The one block outside the loop that enters it.
    let mut entries = body.blocks.iter().enumerate().filter(|(b, block)| {
        !blocks.contains(b) && crate::preempt::successors(&block.terminator).contains(header)
    });
    let (entry, entering) = entries.next()?;
    // The call joins the end of that block, so the block must hand straight
    // to the loop: a call ending it could share the vector again.
    if entries.next().is_some() || !matches!(entering.terminator, Terminator::Goto { .. }) {
        return None;
    }
    Some(CowSite { block: entry, stmt: None })
}
