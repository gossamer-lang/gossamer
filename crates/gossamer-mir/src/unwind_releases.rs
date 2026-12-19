//! Releases for the values a frame owns when a panic unwinds it.
//!
//! The drops pass gives back a frame's counted values on its normal exits.
//! A panic leaves through the body's landing pad instead, so the pad has to
//! give back what the normal exits would have: at each point, the values a
//! release on some path ahead would give back before anything replaces them.
//! Locals `__gos_unwind_releases_<n>` hold that set as a bitmask, written at
//! each call where it changes; the pad runs the pending deferred expressions
//! first, then tests one bit per release, so its code grows with the number
//! of releases and not with the number of calls.
//!
//! Releases tolerate a null value, and every local a release names is nulled
//! at entry or assigned before its first release. A set names only the
//! releases whose place may hold a value at that point, so a value another
//! branch makes is not part of the set until a path to the point makes it.

use std::collections::HashSet;

use gossamer_types::{IntTy, TyCtxt, TyKind};

use crate::ir::{
    BasicBlock, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Projection, Rvalue,
    Statement, StatementKind, Terminator,
};
use crate::lower::builder::unwind::{
    CLEANUP_PAD_ARM, NOTE_PAD_ARM, UNWIND_PROBE_NAME, UNWIND_REGION_NAME, UnwindPads,
};

/// Debug-name prefix of the locals holding, as a bitmask, the releases a
/// fault at the current point gives back.
pub const UNWIND_RELEASES_NAME: &str = "__gos_unwind_releases";

/// One release the body's normal code makes: the place it gives back and the
/// call that does it.
#[derive(Clone)]
struct Release {
    place: Place,
    rvalue: Rvalue,
}

/// A fixed-size set of release indices.
#[derive(Clone, PartialEq, Eq)]
struct Set(Vec<u64>);

impl Set {
    fn empty(len: usize) -> Self {
        Self(vec![0; len.div_ceil(64)])
    }
    fn insert(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }
    fn remove(&mut self, i: usize) {
        self.0[i / 64] &= !(1 << (i % 64));
    }
    fn union_with(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for (word, extra) in self.0.iter_mut().zip(&other.0) {
            let merged = *word | extra;
            changed |= merged != *word;
            *word = merged;
        }
        changed
    }
    fn intersect_with(&mut self, other: &Self) {
        for (word, kept) in self.0.iter_mut().zip(&other.0) {
            *word &= kept;
        }
    }
    fn members(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(w, word)| {
            (0..64)
                .filter(move |b| word & (1 << b) != 0)
                .map(move |b| w * 64 + b)
        })
    }
}

/// The calls that give back the value at their first argument.
fn is_release(name: &str) -> bool {
    crate::uniqueness::is_release_intrinsic(name)
        || matches!(name, "gos_rt_json_free" | "gos_rt_rc_weak_release")
}

/// A place reached from its local through fields alone.
fn fields_only(place: &Place) -> bool {
    place
        .projection
        .iter()
        .all(|step| matches!(step, Projection::Field(_)))
}

/// The release `stmt` makes, as the pad repeats it: a vector a return may
/// hand back is given back outright, since an unwinding frame returns none.
fn release_of(stmt: &Statement) -> Option<Release> {
    let StatementKind::Assign {
        rvalue: Rvalue::CallIntrinsic { name, args },
        ..
    } = &stmt.kind
    else {
        return None;
    };
    let Some(Operand::Copy(place)) = args.first() else {
        return None;
    };
    if !fields_only(place) {
        return None;
    }
    if *name == "gos_rt_vec_free_unless_returned" {
        return Some(Release {
            place: place.clone(),
            rvalue: Rvalue::CallIntrinsic {
                name: "gos_rt_vec_free",
                args: vec![Operand::Copy(place.clone())],
            },
        });
    }
    if !is_release(name) || !args[1..].iter().all(|arg| matches!(arg, Operand::Const(_))) {
        return None;
    }
    Some(Release {
        place: place.clone(),
        rvalue: Rvalue::CallIntrinsic {
            name,
            args: args.clone(),
        },
    })
}

/// Whether a write to `written` replaces the value at `held`.
fn replaces(written: &Place, held: &Place) -> bool {
    written.local == held.local
        && fields_only(written)
        && held.projection.starts_with(&written.projection)
}

/// The places `stmt` writes as a whole.
fn written_places(stmt: &Statement) -> Vec<&Place> {
    match &stmt.kind {
        StatementKind::Assign { place, .. } => vec![place],
        StatementKind::IterSource { dst, .. } | StatementKind::IterAdapter { dst, .. } => vec![dst],
        StatementKind::IterNext { dst_option, .. } => vec![dst_option],
        StatementKind::StorageLive(_)
        | StatementKind::StorageDead(_)
        | StatementKind::SetDiscriminant { .. }
        | StatementKind::StaticStore { .. }
        | StatementKind::Nop => Vec::new(),
    }
}

/// The blocks a terminator continues in.
fn successors(terminator: &Terminator) -> Vec<BlockId> {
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

/// Whether a fault can leave the body at `stmt`: any call it makes.
fn may_fault(stmt: &Statement) -> bool {
    matches!(
        &stmt.kind,
        StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, .. },
            ..
        } if !is_release(name) && *name != "gos_rt_vec_free_unless_returned"
    )
}

struct Analysis<'a> {
    releases: &'a [Release],
    /// The release each statement makes, by block and statement.
    made: Vec<Vec<Option<usize>>>,
    /// The blocks of the deferred expressions' pads, which the analysis
    /// leaves out.
    pad_code: &'a HashSet<BlockId>,
}

impl Analysis<'_> {
    fn kill(&self, set: &mut Set, written: &Place) {
        for (i, release) in self.releases.iter().enumerate() {
            if replaces(written, &release.place) {
                set.remove(i);
            }
        }
    }

    /// The set before `stmt` given the set after it.
    fn step_stmt(&self, set: &mut Set, block: usize, index: usize, stmt: &Statement) {
        for place in written_places(stmt) {
            self.kill(set, place);
        }
        if let Some(release) = self.made[block][index] {
            set.insert(release);
        }
    }

    /// The set before `terminator` given the set after it.
    fn step_terminator(&self, set: &mut Set, terminator: &Terminator) {
        if let Terminator::Call { destination, .. } = terminator {
            self.kill(set, destination);
        }
    }

    /// The releases whose place may hold a value after `stmt`, given those
    /// before it. A write of the whole place replaces what it held, and holds
    /// a value unless it writes the constant zero; a write of a part of it
    /// gives it one.
    fn hold_stmt(&self, held: &mut Set, stmt: &Statement) {
        let zero = matches!(
            &stmt.kind,
            StatementKind::Assign {
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                ..
            }
        );
        for written in written_places(stmt) {
            for (i, release) in self.releases.iter().enumerate() {
                if replaces(written, &release.place) {
                    held.remove(i);
                    if !zero {
                        held.insert(i);
                    }
                } else if written.local == release.place.local
                    && written.projection.starts_with(&release.place.projection)
                {
                    held.insert(i);
                }
            }
        }
    }

    /// The releases whose place may hold a value after `terminator`.
    fn hold_terminator(&self, held: &mut Set, terminator: &Terminator) {
        if let Terminator::Call { destination, .. } = terminator {
            for (i, release) in self.releases.iter().enumerate() {
                if release.place.local == destination.local {
                    held.insert(i);
                }
            }
        }
    }

    /// The releases whose place may hold a value on entry to each block, to a
    /// fixed point. A parameter holds its value from entry, and so does a
    /// local whose address the body takes, which a callee may write.
    fn held_sets(&self, body: &Body) -> Vec<Set> {
        let mut at_entry = Set::empty(self.releases.len());
        let borrowed = borrowed_locals(body, self.pad_code);
        for (i, release) in self.releases.iter().enumerate() {
            let local = release.place.local;
            if (1..=body.arity).contains(&local.0) || borrowed.contains(&local) {
                at_entry.insert(i);
            }
        }
        let mut held = vec![Set::empty(self.releases.len()); body.blocks.len()];
        let Some(first) = held.first_mut() else {
            return held;
        };
        *first = at_entry;
        let mut changed = true;
        while changed {
            changed = false;
            for (bi, block) in body.blocks.iter().enumerate() {
                if self.pad_code.contains(&block.id) {
                    continue;
                }
                let mut set = held[bi].clone();
                for stmt in &block.stmts {
                    self.hold_stmt(&mut set, stmt);
                }
                self.hold_terminator(&mut set, &block.terminator);
                for succ in successors(&block.terminator) {
                    if !self.pad_code.contains(&succ) {
                        changed |= held[succ.as_u32() as usize].union_with(&set);
                    }
                }
            }
        }
        held
    }
}

/// The locals whose address the body's own code takes.
fn borrowed_locals(body: &Body, pad_code: &HashSet<BlockId>) -> HashSet<Local> {
    body.blocks
        .iter()
        .filter(|block| !pad_code.contains(&block.id))
        .flat_map(|block| &block.stmts)
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                rvalue: Rvalue::Ref { place, .. },
                ..
            } => Some(place.local),
            _ => None,
        })
        .collect()
}

/// `local = value`, a statement the pass adds.
fn set_int(local: Local, value: i128, span: gossamer_lex::Span) -> Statement {
    Statement {
        kind: StatementKind::Assign {
            place: Place::local(local),
            rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(value))),
        },
        span,
        inlined: None,
    }
}

/// The releases the body's own code makes, outside `pad_code`, and the one
/// each statement makes.
fn collect_releases(
    body: &Body,
    pad_code: &HashSet<BlockId>,
) -> (Vec<Release>, Vec<Vec<Option<usize>>>) {
    let mut releases: Vec<Release> = Vec::new();
    let mut made = Vec::with_capacity(body.blocks.len());
    for block in &body.blocks {
        let in_pad = pad_code.contains(&block.id);
        let row = block
            .stmts
            .iter()
            .map(|stmt| {
                let release = if in_pad { None } else { release_of(stmt) }?;
                let known = releases.iter().position(|r| r.place == release.place);
                Some(known.unwrap_or_else(|| {
                    releases.push(release);
                    releases.len() - 1
                }))
            })
            .collect();
        made.push(row);
    }
    (releases, made)
}

/// Where the bitmask locals are written.
struct Plan {
    /// (block, the statement index the write goes before, word, value)
    marks: Vec<(usize, usize, usize, u64)>,
    /// Whether any point leaves anything to release.
    any: bool,
    /// Per release, at how many faulting points it is pending.
    pending_at: Vec<usize>,
}

impl Analysis<'_> {
    /// The union of what `block`'s successors outside the pads have pending.
    fn after_block(&self, block: &BasicBlock, entry: &[Set]) -> Set {
        let mut set = Set::empty(self.releases.len());
        for succ in successors(&block.terminator) {
            if !self.pad_code.contains(&succ) {
                set.union_with(&entry[succ.as_u32() as usize]);
            }
        }
        set
    }

    /// The releases pending on entry to each block, to a fixed point.
    fn entry_sets(&self, body: &Body) -> Vec<Set> {
        let mut entry = vec![Set::empty(self.releases.len()); body.blocks.len()];
        let mut changed = true;
        while changed {
            changed = false;
            for (bi, block) in body.blocks.iter().enumerate().rev() {
                if self.pad_code.contains(&block.id) {
                    continue;
                }
                let mut set = self.after_block(block, &entry);
                self.step_terminator(&mut set, &block.terminator);
                for (si, stmt) in block.stmts.iter().enumerate().rev() {
                    self.step_stmt(&mut set, bi, si, stmt);
                }
                changed |= entry[bi].union_with(&set);
            }
        }
        entry
    }

    /// `set` without a release of a part of a value whose whole release is
    /// in it too: the whole one gives back what its parts hold.
    fn canonical(&self, mut set: Set) -> Set {
        let members: Vec<usize> = set.members().collect();
        for &i in &members {
            let place = &self.releases[i].place;
            let covered = members.iter().any(|&j| {
                let whole = &self.releases[j].place;
                j != i
                    && whole.local == place.local
                    && whole.projection.len() < place.projection.len()
                    && place.projection.starts_with(&whole.projection)
            });
            if covered {
                set.remove(i);
            }
        }
        set
    }

    /// The bitmask writes before each faulting point: each word whose value
    /// differs from the one it already holds there. A block starts from the
    /// values every path into it leaves, so a straight run of blocks holding
    /// the same values writes them once.
    fn plan(&self, body: &Body, entry: &[Set], held: &[Set]) -> Plan {
        let mut plan = Plan {
            marks: Vec::new(),
            any: false,
            pending_at: vec![0; self.releases.len()],
        };
        let words = self.releases.len().div_ceil(64);
        // The mask values each block's faulting points need, in order.
        let mut points: Vec<Vec<(usize, Vec<u64>)>> = vec![Vec::new(); body.blocks.len()];
        for (bi, block) in body.blocks.iter().enumerate() {
            if self.pad_code.contains(&block.id) {
                continue;
            }
            let mut before_term = self.after_block(block, entry);
            self.step_terminator(&mut before_term, &block.terminator);
            let mut before = vec![Set::empty(self.releases.len()); block.stmts.len()];
            let mut set = before_term.clone();
            for (si, stmt) in block.stmts.iter().enumerate().rev() {
                self.step_stmt(&mut set, bi, si, stmt);
                before[si].clone_from(&set);
            }
            let mut holding = held[bi].clone();
            let mut mark = |si: usize, set: &Set, holding: &Set, plan: &mut Plan| {
                let mut pending = set.clone();
                pending.intersect_with(holding);
                let canonical = self.canonical(pending);
                for i in canonical.members() {
                    plan.pending_at[i] += 1;
                }
                plan.any |= canonical.0.iter().any(|w| *w != 0);
                points[bi].push((si, canonical.0));
            };
            for (si, stmt) in block.stmts.iter().enumerate() {
                if may_fault(stmt) {
                    mark(si, &before[si], &holding, &mut plan);
                }
                self.hold_stmt(&mut holding, stmt);
            }
            if matches!(
                block.terminator,
                Terminator::Call { .. } | Terminator::Assert { .. } | Terminator::Panic { .. }
            ) {
                mark(block.stmts.len(), &before_term, &holding, &mut plan);
            }
        }
        let held_on_entry = self.mask_values_on_entry(body, &points, words);
        for (bi, block_points) in points.iter().enumerate() {
            let mut current = held_on_entry[bi].clone();
            for (si, now) in block_points {
                for w in 0..words {
                    if current[w] != Some(now[w]) {
                        plan.marks.push((bi, *si, w, now[w]));
                        current[w] = Some(now[w]);
                    }
                }
            }
        }
        plan
    }

    /// The value each mask word holds on entry to each block outside the pads,
    /// where every path into the block leaves the same one. A block leaves the
    /// values of its last faulting point, or those it was entered with when it
    /// has none; the body's entry starts with none known.
    fn mask_values_on_entry(
        &self,
        body: &Body,
        points: &[Vec<(usize, Vec<u64>)>],
        words: usize,
    ) -> Vec<Vec<Option<u64>>> {
        let unknown = vec![None; words];
        let mut on_entry: Vec<Option<Vec<Option<u64>>>> = vec![None; body.blocks.len()];
        if body.blocks.is_empty() {
            return Vec::new();
        }
        on_entry[0] = Some(unknown.clone());
        let mut pending = vec![0usize];
        while let Some(bi) = pending.pop() {
            let block = &body.blocks[bi];
            if self.pad_code.contains(&block.id) {
                continue;
            }
            let leaves = match points[bi].last() {
                Some((_, now)) => now.iter().map(|w| Some(*w)).collect(),
                None => on_entry[bi].clone().unwrap_or_else(|| unknown.clone()),
            };
            for succ in successors(&block.terminator) {
                if self.pad_code.contains(&succ) {
                    continue;
                }
                let si = succ.as_u32() as usize;
                let merged: Vec<Option<u64>> = match &on_entry[si] {
                    None => leaves.clone(),
                    Some(known) => known
                        .iter()
                        .zip(&leaves)
                        .map(|(a, b)| if a == b { *a } else { None })
                        .collect(),
                };
                if on_entry[si].as_ref() != Some(&merged) {
                    on_entry[si] = Some(merged);
                    pending.push(si);
                }
            }
        }
        on_entry
            .into_iter()
            .map(|state| state.unwrap_or_else(|| unknown.clone()))
            .collect()
    }
}

/// Adds the pad code that gives back each release whose bit the masks set,
/// and answers its first block.
fn add_dispatch(
    body: &mut Body,
    tcx: &TyCtxt,
    i64_ty: gossamer_types::Ty,
    releases: &[Release],
    masks: &[Local],
) -> BlockId {
    let span = body.span;
    let final_resume = push_block(body, Vec::new(), Terminator::Resume);
    // The chain is built from its end: each release tests its bit and goes
    // on to the next one.
    let mut next = final_resume;
    let chosen: Vec<Local> = (0..masks.len())
        .map(|w| push_local(body, i64_ty, &format!("__gos_unwind_releases_chosen_{w}")))
        .collect();
    for (i, release) in releases.iter().enumerate().rev() {
        let sink = push_temp(body, tcx);
        let give_back = push_block(
            body,
            vec![Statement {
                kind: StatementKind::Assign {
                    place: Place::local(sink),
                    rvalue: release.rvalue.clone(),
                },
                span,
                inlined: None,
            }],
            Terminator::Goto { target: next },
        );
        let bit = push_local(body, i64_ty, "");
        let test = push_block(
            body,
            vec![Statement {
                kind: StatementKind::Assign {
                    place: Place::local(bit),
                    rvalue: Rvalue::BinaryOp {
                        op: crate::ir::BinOp::BitAnd,
                        lhs: Operand::Copy(Place::local(chosen[i / 64])),
                        rhs: Operand::Const(ConstValue::Int(i128::from(
                            (1u64 << (i % 64)).cast_signed(),
                        ))),
                    },
                },
                span,
                inlined: None,
            }],
            Terminator::SwitchInt {
                discriminant: Operand::Copy(Place::local(bit)),
                arms: vec![(0, next)],
                default: give_back,
            },
        );
        next = test;
    }
    let mut stmts = Vec::new();
    for (mask, chosen) in masks.iter().zip(&chosen) {
        stmts.push(Statement {
            kind: StatementKind::Assign {
                place: Place::local(*chosen),
                rvalue: Rvalue::Use(Operand::Copy(Place::local(*mask))),
            },
            span,
            inlined: None,
        });
        // A fault in a release reaches the pads again, which then give back
        // nothing a second time.
        stmts.push(set_int(*mask, 0, span));
    }
    if let Some(region) = named_local(body, UNWIND_REGION_NAME) {
        stmts.push(set_int(region, 0, span));
    }
    push_block(body, stmts, Terminator::Goto { target: next })
}

fn named_local(body: &Body, name: &str) -> Option<Local> {
    let at = body.locals.iter().position(|decl| {
        decl.debug_name
            .as_ref()
            .is_some_and(|ident| ident.name == name)
    })?;
    u32::try_from(at).ok().map(Local)
}

/// Gives `body` landing-pad code releasing the values it owns where a panic
/// leaves it. `tcx` supplies the integer type of the locals it adds.
pub fn add_unwind_releases(body: &mut Body, tcx: &TyCtxt) {
    let Some(i64_ty) = tcx.interned(&TyKind::Int(IntTy::I64)) else {
        return;
    };
    let existing = UnwindPads::of(body);
    let pad_code = existing
        .as_ref()
        .map(|pads| pads.pad_code.clone())
        .unwrap_or_default();
    let (releases, made) = collect_releases(body, &pad_code);
    if releases.is_empty() {
        return;
    }
    let first = Analysis {
        releases: &releases,
        made,
        pad_code: &pad_code,
    };
    let plan = first.plan(body, &first.entry_sets(body), &first.held_sets(body));
    if !plan.any {
        return;
    }
    // The chain gives back the values pending at the fewest points first.
    // Scopes nest, so a value pending at more points is held over the shorter
    // lives of the ones before it, and the chains the backends copy for each
    // call end alike: they share those ends instead of copying them per call.
    let mut order: Vec<usize> = (0..releases.len()).collect();
    order.sort_by_key(|&i| plan.pending_at[i]);
    let mut renumbered = vec![0; releases.len()];
    for (new, &old) in order.iter().enumerate() {
        renumbered[old] = new;
    }
    let Analysis { made, .. } = first;
    let made: Vec<Vec<Option<usize>>> = made
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|r| r.map(|old| renumbered[old]))
                .collect()
        })
        .collect();
    let releases: Vec<Release> = order.iter().map(|&old| releases[old].clone()).collect();
    let analysis = Analysis {
        releases: &releases,
        made,
        pad_code: &pad_code,
    };
    let plan = analysis.plan(body, &analysis.entry_sets(body), &analysis.held_sets(body));
    let masks: Vec<Local> = (0..releases.len().div_ceil(64))
        .map(|w| push_local(body, i64_ty, &format!("{UNWIND_RELEASES_NAME}_{w}")))
        .collect();
    let span = body.span;
    for (bi, si, w, value) in plan.marks.into_iter().rev() {
        body.blocks[bi]
            .stmts
            .insert(si, set_int(masks[w], i128::from(value.cast_signed()), span));
    }
    let dispatch = add_dispatch(body, tcx, i64_ty, &releases, &masks);
    match existing {
        Some(pads) => {
            // The pending deferred expressions run first, while the values
            // they name are still held.
            for id in &pads.pad_code {
                let block = &mut body.blocks[id.as_u32() as usize];
                if matches!(block.terminator, Terminator::Resume) {
                    block.terminator = Terminator::Goto { target: dispatch };
                }
            }
            for mask in masks.iter().rev() {
                body.blocks[0].stmts.insert(0, set_int(*mask, 0, span));
            }
        }
        None => give_entry_pads(body, i64_ty, &masks, dispatch),
    }
}

/// Gives a body without deferred expressions the entry probe and the two
/// pads the backends reach on a fault, both continuing at `dispatch`.
fn give_entry_pads(
    body: &mut Body,
    i64_ty: gossamer_types::Ty,
    masks: &[Local],
    dispatch: BlockId,
) {
    let span = body.span;
    let probe = push_local(body, i64_ty, UNWIND_PROBE_NAME);
    // Every block moves up one place, so the probe's block is the entry and
    // the blocks keep the order lowering gave them, which the backends build
    // their code in.
    for block in &mut body.blocks {
        block.id = BlockId(block.id.0 + 1);
        shift_targets(&mut block.terminator);
    }
    let dispatch = BlockId(dispatch.0 + 1);
    let mut entry_stmts: Vec<Statement> =
        masks.iter().map(|mask| set_int(*mask, 0, span)).collect();
    entry_stmts.push(Statement {
        kind: StatementKind::Assign {
            place: Place::local(probe),
            rvalue: Rvalue::CallIntrinsic {
                name: "gos_unwind_probe",
                args: Vec::new(),
            },
        },
        span,
        inlined: None,
    });
    body.blocks.insert(
        0,
        BasicBlock {
            id: BlockId(0),
            stmts: entry_stmts,
            terminator: Terminator::Unreachable,
            span,
            terminator_span: None,
            terminator_inlined: None,
        },
    );
    let cleanup_pad = push_block(body, Vec::new(), Terminator::Goto { target: dispatch });
    let note_pad = push_block(body, Vec::new(), Terminator::Goto { target: dispatch });
    body.blocks[0].terminator = Terminator::SwitchInt {
        discriminant: Operand::Copy(Place::local(probe)),
        arms: vec![(CLEANUP_PAD_ARM, cleanup_pad), (NOTE_PAD_ARM, note_pad)],
        default: BlockId(1),
    };
}

/// Moves every edge of `terminator` up one block.
fn shift_targets(terminator: &mut Terminator) {
    let up = |target: &mut BlockId| *target = BlockId(target.0 + 1);
    match terminator {
        Terminator::Goto { target } | Terminator::Drop { target, .. } => up(target),
        Terminator::Assert { target, .. } => up(target),
        Terminator::Call { target, .. } => {
            if let Some(target) = target {
                up(target);
            }
        }
        Terminator::SwitchInt { arms, default, .. } => {
            for (_, target) in arms {
                up(target);
            }
            up(default);
        }
        Terminator::Return
        | Terminator::Resume
        | Terminator::Unreachable
        | Terminator::Panic { .. } => {}
    }
}

fn push_local(body: &mut Body, ty: gossamer_types::Ty, name: &str) -> Local {
    body.locals.push(LocalDecl {
        ty,
        debug_name: (!name.is_empty()).then(|| gossamer_ast::Ident::new(name)),
        mutable: true,
        region: false,
    });
    Local(u32::try_from(body.locals.len() - 1).unwrap_or(u32::MAX))
}

fn push_temp(body: &mut Body, tcx: &TyCtxt) -> Local {
    let ty = tcx
        .unit_interned()
        .or_else(|| tcx.interned(&TyKind::Int(IntTy::I64)));
    body.locals.push(LocalDecl {
        ty: ty.unwrap_or_else(|| body.locals[0].ty),
        debug_name: None,
        mutable: false,
        region: false,
    });
    Local(u32::try_from(body.locals.len() - 1).unwrap_or(u32::MAX))
}

fn push_block(body: &mut Body, stmts: Vec<Statement>, terminator: Terminator) -> BlockId {
    let id = BlockId(u32::try_from(body.blocks.len()).unwrap_or(u32::MAX));
    body.blocks.push(BasicBlock {
        id,
        stmts,
        terminator,
        span: body.span,
        terminator_span: None,
        terminator_inlined: None,
    });
    id
}
