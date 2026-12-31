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

use std::collections::{HashMap, HashSet};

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
    fn contains(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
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
        || matches!(
            name,
            "gos_rt_json_free"
                | "gos_rt_rc_weak_release"
                | "gos_rt_lazy_iter_drop_i64"
                | "gos_rt_lazy_iter_drop_pair_i64"
        )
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

/// The releases each statement moves, by block and statement, as pairs of the
/// new place's release and the old place's.
type Moves = Vec<Vec<Vec<(usize, usize)>>>;

struct Analysis<'a> {
    releases: &'a [Release],
    /// The release each statement makes, by block and statement.
    made: Vec<Vec<Option<usize>>>,
    /// The releases each statement moves, by block and statement.
    moved: Moves,
    /// The releases each statement gives a value the place does not own yet,
    /// by block and statement; the terminator's come last.
    lent: Vec<Vec<Vec<usize>>>,
    /// The blocks of the deferred expressions' pads, which the analysis
    /// leaves out.
    pad_code: &'a HashSet<BlockId>,
    /// The locals each local is copied from.
    copied_from: &'a HashMap<Local, Vec<Local>>,
    /// The statements that read a variable back through a `&mut` of it, by
    /// block and statement. They change nothing for a variable in memory.
    read_back: &'a HashSet<(usize, usize)>,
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
        if self.read_back.contains(&(block, index)) {
            return;
        }
        let moved = &self.moved[block][index];
        let moved: Vec<usize> = moved
            .iter()
            .filter(|(to, _)| set.contains(*to))
            .map(|(_, from)| *from)
            .collect();
        for place in written_places(stmt) {
            self.kill(set, place);
        }
        for from in moved {
            set.insert(from);
        }
        if let Some(release) = self.made[block][index] {
            set.insert(release);
        }
    }

    /// The set before `terminator` given the set after it.
    fn step_terminator(&self, set: &mut Set, terminator: &Terminator) {
        match terminator {
            Terminator::Call { destination, .. } => self.kill(set, destination),
            // The caller releases the returned value, which this frame owns
            // until it returns.
            Terminator::Return => {
                for (i, release) in self.releases.iter().enumerate() {
                    if release.place.local == Local(0) {
                        set.insert(i);
                    }
                }
            }
            _ => {}
        }
    }

    /// The releases whose place may hold a value after `stmt`, given those
    /// before it. A write of the whole place replaces what it held, and holds
    /// a value unless it writes the constant zero; a write of a part of it
    /// gives it one.
    fn hold_stmt(&self, held: &mut Set, block: usize, index: usize, stmt: &Statement) {
        if self.read_back.contains(&(block, index)) {
            return;
        }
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
        for &i in &self.lent[block][index] {
            held.remove(i);
        }
        if let Some(place) = retained_place(stmt)
            && let Some(i) = self.releases.iter().position(|r| r.place == *place)
        {
            held.insert(i);
        }
    }

    /// The releases whose place may hold a value after `terminator`.
    fn hold_terminator(&self, held: &mut Set, block: usize, terminator: &Terminator) {
        if let Terminator::Call { destination, .. } = terminator {
            for (i, release) in self.releases.iter().enumerate() {
                if release.place.local == destination.local {
                    held.insert(i);
                }
            }
        }
        for &i in self.lent[block].last().into_iter().flatten() {
            held.remove(i);
        }
    }

    /// The releases whose place may hold a value on entry to each block, to a
    /// fixed point. A parameter holds its value from entry, unless
    /// the body retains it first, and so does a
    /// local whose address the body takes, which a callee may write.
    fn held_sets(&self, body: &Body) -> Vec<Set> {
        let mut at_entry = Set::empty(self.releases.len());
        let borrowed = borrowed_locals(body, self.pad_code);
        let retained = retained_places(body, self.pad_code, self.releases);
        for (i, release) in self.releases.iter().enumerate() {
            let local = release.place.local;
            let owned_param = (1..=body.arity).contains(&local.0) && !retained[i];
            if owned_param || borrowed.contains(&local) {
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
                for (si, stmt) in block.stmts.iter().enumerate() {
                    self.hold_stmt(&mut set, bi, si, stmt);
                }
                self.hold_terminator(&mut set, bi, &block.terminator);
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

/// The statements `x = *r` where `r` is only ever `&mut x`, by block and
/// statement: a call given `r` may have changed `x`, and this reads it back.
fn read_back_statements(body: &Body, pad_code: &HashSet<BlockId>) -> HashSet<(usize, usize)> {
    let mut targets: HashMap<Local, Option<Local>> = HashMap::new();
    let statements = || {
        body.blocks
            .iter()
            .enumerate()
            .filter(|(_, block)| !pad_code.contains(&block.id))
            .flat_map(|(bi, block)| {
                block
                    .stmts
                    .iter()
                    .enumerate()
                    .map(move |(si, stmt)| (bi, si, stmt))
            })
    };
    for (_, _, stmt) in statements() {
        for written in written_places(stmt) {
            if !written.projection.is_empty() {
                continue;
            }
            let target = match &stmt.kind {
                StatementKind::Assign {
                    rvalue: Rvalue::Ref { place, .. },
                    ..
                } if place.projection.is_empty() => Some(place.local),
                _ => None,
            };
            targets
                .entry(written.local)
                .and_modify(|known| {
                    if *known != target {
                        *known = None;
                    }
                })
                .or_insert(target);
        }
    }
    for block in &body.blocks {
        if let Terminator::Call { destination, .. } = &block.terminator {
            targets.insert(destination.local, None);
        }
    }
    statements()
        .filter_map(|(bi, si, stmt)| match &stmt.kind {
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(from)),
            } if place.projection.is_empty()
                && matches!(from.projection.as_slice(), [Projection::Deref])
                && from.local.0 > body.arity
                && targets.get(&from.local) == Some(&Some(place.local)) =>
            {
                Some((bi, si))
            }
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

/// The releases already in the body, outside `pad_code`, and the one
/// each statement makes.
///
/// A backend that keeps a variable in a register reads it back only after a
/// callee given a `&mut` of it returns. A panic in that callee leaves the
/// register with a `json::Value` the callee may have freed, and the handle has
/// no count to say so, so such a variable is left to leak there.
fn collect_releases(
    body: &Body,
    pad_code: &HashSet<BlockId>,
    keeps_variables_in_registers: bool,
) -> (Vec<Release>, Vec<Vec<Option<usize>>>) {
    let borrowed = if keeps_variables_in_registers {
        borrowed_locals(body, pad_code)
    } else {
        HashSet::new()
    };
    let mut releases: Vec<Release> = Vec::new();
    let mut made = Vec::with_capacity(body.blocks.len());
    for block in &body.blocks {
        let in_pad = pad_code.contains(&block.id);
        let row = block
            .stmts
            .iter()
            .map(|stmt| {
                let release = if in_pad { None } else { release_of(stmt) }?;
                if borrowed.contains(&release.place.local)
                    && matches!(
                        &release.rvalue,
                        Rvalue::CallIntrinsic {
                            name: "gos_rt_json_free",
                            ..
                        }
                    )
                {
                    return None;
                }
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

/// Whether `rvalue` is a zero word or an empty `Option` / `Result`, which
/// needs no release.
fn is_empty_value(rvalue: &Rvalue) -> bool {
    match rvalue {
        Rvalue::Use(Operand::Const(ConstValue::Int(0))) => true,
        Rvalue::CallIntrinsic { name, args } => {
            *name == "gos_rt_result_new"
                && matches!(
                    args.as_slice(),
                    [
                        Operand::Const(ConstValue::Int(1)),
                        Operand::Const(ConstValue::Int(0))
                    ]
                )
        }
        _ => false,
    }
}

/// Whether `a` and `b` are different variables, or different fields of one.
fn apart(a: &Place, b: &Place) -> bool {
    a.local != b.local
        || a.projection
            .iter()
            .zip(&b.projection)
            .any(|(x, y)| matches!((x, y), (Projection::Field(x), Projection::Field(y)) if x != y))
}

/// Whether `block` empties `held` after statement `index`, with no statement
/// that uses it in between.
fn zeroed_after(block: &BasicBlock, index: usize, held: &Place) -> bool {
    for stmt in &block.stmts[index + 1..] {
        match &stmt.kind {
            StatementKind::Assign { place, rvalue }
                if replaces(place, held) && is_empty_value(rvalue) =>
            {
                return true;
            }
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(value),
            } if apart(place, held)
                && match value {
                    Operand::Copy(read) => apart(read, held),
                    _ => true,
                } =>
            {
                continue;
            }
            _ => {}
        }
        if crate::opt::stmt_mentions_local(stmt, held.local) {
            return false;
        }
    }
    false
}

/// The releases `block.stmts[index]` moves from one place to another. A copy
/// is a move when the block then zeroes the old place, with no statement that
/// uses it in between. Before the move, the old place's release stands for the
/// new place's.
fn moved_releases(block: &BasicBlock, index: usize, releases: &[Release]) -> Vec<(usize, usize)> {
    let StatementKind::Assign {
        place: to,
        rvalue: Rvalue::Use(Operand::Copy(from)),
    } = &block.stmts[index].kind
    else {
        return Vec::new();
    };
    if !fields_only(to) || !fields_only(from) || to.local == from.local {
        return Vec::new();
    }
    releases
        .iter()
        .enumerate()
        .filter(|(_, release)| replaces(to, &release.place))
        .filter_map(|(new, release)| {
            let mut held = from.clone();
            held.projection
                .extend_from_slice(&release.place.projection[to.projection.len()..]);
            let old = releases.iter().position(|r| r.place == held)?;
            zeroed_after(block, index, &held).then_some((new, old))
        })
        .collect()
}

/// The releases each statement of `body` moves (see [`moved_releases`] and
/// [`collect_transfers`]).
fn collect_moves(
    body: &Body,
    transfers: &[Transfer],
    returned: &[Returned],
    releases: &[Release],
) -> Moves {
    let mut moves: Moves = body
        .blocks
        .iter()
        .map(|block| {
            (0..block.stmts.len())
                .map(|index| moved_releases(block, index, releases))
                .collect()
        })
        .collect();
    let position = |place: &Place| releases.iter().position(|r| r.place == *place);
    for transfer in transfers {
        for (new, release) in releases.iter().enumerate() {
            if replaces(&transfer.to, &release.place)
                && let Some(old) = position(&transfer.source_of(&release.place))
            {
                moves[transfer.block][transfer.stmt].push((new, old));
            }
        }
    }
    for value in returned {
        if let (Some(new), Some(old)) =
            (position(&value.slot.place), position(&value.release.place))
        {
            moves[value.block][value.stmt].push((new, old));
        }
    }
    moves
}

/// One value a statement copies out of a place that never releases it.
struct Transfer {
    block: usize,
    stmt: usize,
    to: Place,
    from: Place,
}

impl Transfer {
    /// The place whose value is at `held`, a place inside `to`, after the copy.
    fn source_of(&self, held: &Place) -> Place {
        let mut source = self.from.clone();
        source
            .projection
            .extend_from_slice(&held.projection[self.to.projection.len()..]);
        source
    }
}

/// The copies after which `to` alone releases the value `from` had. The body
/// never retains either one, so the one release `to` makes is for the value
/// `from` was given.
fn collect_transfers(
    body: &Body,
    pad_code: &HashSet<BlockId>,
    origins: &Origins<'_>,
) -> Vec<Transfer> {
    let mut retained: HashSet<Local> = HashSet::new();
    for stmt in body.blocks.iter().flat_map(|block| &block.stmts) {
        if let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } = &stmt.kind
            && name.contains("retain")
        {
            retained.extend(args.iter().filter_map(|arg| match arg {
                Operand::Copy(place) => Some(place.local),
                _ => None,
            }));
        }
    }
    let mut copied_from: HashMap<Local, Local> = HashMap::new();
    for block in &body.blocks {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(source)),
            } = &stmt.kind
                && place.projection.is_empty()
                // The copy has a reference counted for it, so the retain says
                // nothing about what happens to the copy afterwards.
                && !counted_for_copy(block, si, source)
            {
                copied_from.entry(place.local).or_insert(source.local);
            }
        }
    }
    let never_retained = |local: Local| {
        let mut seen = HashSet::new();
        let mut next = Some(local);
        while let Some(at) = next {
            if retained.contains(&at) {
                return false;
            }
            if !seen.insert(at) {
                break;
            }
            next = copied_from.get(&at).copied();
        }
        true
    };
    let mut transfers = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        if pad_code.contains(&block.id) {
            continue;
        }
        for (si, stmt) in block.stmts.iter().enumerate() {
            for (to, from) in copies_of(stmt) {
                if fields_only(&to)
                    && !retained.contains(&to.local)
                    && from.local.0 > body.arity
                    && (from.projection.is_empty() || origins.built_part(from))
                    && never_retained(from.local)
                {
                    transfers.push(Transfer {
                        block: bi,
                        stmt: si,
                        to,
                        from: from.clone(),
                    });
                }
            }
        }
    }
    transfers
}

/// The value that needs no release, for a place `helper` releases, or `None`
/// when the pass adds no release through that helper.
fn empty_value_for(helper: &str) -> Option<Rvalue> {
    match helper {
        "gos_rt_rc_release"
        | "gos_rt_vec_free"
        | "gos_rt_str_free_typed"
        | "gos_rt_map_free"
        | "gos_rt_set_free"
        | "gos_rt_deque_free"
        | "gos_rt_json_free"
        | "gos_rt_lazy_iter_drop_i64"
        | "gos_rt_lazy_iter_drop_pair_i64"
        | "gos_rt_map_field_release"
        | "gos_rt_set_field_release"
        | "gos_rt_deque_field_release"
        | "gos_rt_bheap_field_release"
        | "gos_rt_json_field_release" => Some(Rvalue::Use(Operand::Const(ConstValue::Int(0)))),
        "gos_rt_result_payload_release" => Some(Rvalue::CallIntrinsic {
            name: "gos_rt_result_new",
            args: vec![
                Operand::Const(ConstValue::Int(1)),
                Operand::Const(ConstValue::Int(0)),
            ],
        }),
        _ => None,
    }
}

/// A release of `place` through `helper`. The helpers for a field take its
/// address, so a value that is a whole local uses the helper for the value.
fn release_at(place: Place, helper: &'static str, rest: &[Operand]) -> Release {
    let name = if place.projection.is_empty() {
        match helper {
            "gos_rt_map_field_release" => "gos_rt_map_free",
            "gos_rt_set_field_release" => "gos_rt_set_free",
            "gos_rt_deque_field_release" => "gos_rt_deque_free",
            "gos_rt_bheap_field_release" => "gos_rt_vec_free",
            "gos_rt_json_field_release" => "gos_rt_json_free",
            other => other,
        }
    } else {
        helper
    };
    let mut args = vec![Operand::Copy(place.clone())];
    args.extend_from_slice(rest);
    Release {
        place,
        rvalue: Rvalue::CallIntrinsic { name, args },
    }
}

/// A value a statement moves into the return slot, with the release its
/// source needs before that and the one the slot needs after it.
struct Returned {
    block: usize,
    stmt: usize,
    release: Release,
    slot: Release,
}

/// Whether statement `si` of `block` copies the variable `from`, a statement
/// next to it retains it, and the block uses it nowhere else. That reference is
/// then for the copy.
fn counted_for_copy(block: &BasicBlock, si: usize, from: &Place) -> bool {
    if !from.projection.is_empty() {
        return false;
    }
    let is_real = |i: &usize| !matches!(block.stmts[*i].kind, StatementKind::Nop);
    let next_to = [
        (0..si).rev().find(is_real),
        (si + 1..block.stmts.len()).find(is_real),
    ];
    let Some(retain) = next_to
        .into_iter()
        .flatten()
        .find(|&i| retained_place(&block.stmts[i]) == Some(from))
    else {
        return false;
    };
    !block.stmts.iter().enumerate().any(|(i, stmt)| {
        i != si && i != retain && crate::opt::stmt_mentions_local(stmt, from.local)
    }) && !crate::opt::term_mentions_local(&block.terminator, from.local)
}

/// One statement or call that writes a whole local.
enum Definition<'a> {
    Value(&'a Rvalue),
    /// A copy of a place that the block then empties, or counts again for
    /// the copy.
    Moved,
    Call(&'a Operand),
    /// A statement that is no assignment, as an iterator step.
    Other,
}

/// How each local of a body gets its value.
struct Origins<'a> {
    arity: u32,
    definitions: HashMap<Local, Vec<Definition<'a>>>,
}

impl<'a> Origins<'a> {
    fn new(body: &'a Body, pad_code: &HashSet<BlockId>) -> Self {
        let mut definitions: HashMap<Local, Vec<Definition<'a>>> = HashMap::new();
        for block in &body.blocks {
            if pad_code.contains(&block.id) {
                continue;
            }
            for (si, stmt) in block.stmts.iter().enumerate() {
                match &stmt.kind {
                    StatementKind::Assign { place, rvalue } if place.projection.is_empty() => {
                        let moved = matches!(
                            rvalue,
                            Rvalue::Use(Operand::Copy(from))
                                if fields_only(from)
                                    && (zeroed_after(block, si, from)
                                        || counted_for_copy(block, si, from))
                        );
                        definitions.entry(place.local).or_default().push(if moved {
                            Definition::Moved
                        } else {
                            Definition::Value(rvalue)
                        });
                    }
                    StatementKind::Assign { .. } => {}
                    _ => {
                        for place in written_places(stmt) {
                            definitions
                                .entry(place.local)
                                .or_default()
                                .push(Definition::Other);
                        }
                    }
                }
            }
            if let Terminator::Call {
                callee,
                destination,
                ..
            } = &block.terminator
                && destination.projection.is_empty()
            {
                definitions
                    .entry(destination.local)
                    .or_default()
                    .push(Definition::Call(callee));
            }
        }
        Self {
            arity: body.arity,
            definitions,
        }
    }

    fn of(&self, local: Local) -> &[Definition<'a>] {
        self.definitions.get(&local).map_or(&[], Vec::as_slice)
    }

    /// Whether `place` is a field of a local this body builds from its parts.
    fn built_part(&self, place: &Place) -> bool {
        place.local.0 > self.arity
            && !place.projection.is_empty()
            && fields_only(place)
            && self
                .of(place.local)
                .iter()
                .all(|definition| matches!(definition, Definition::Value(Rvalue::Aggregate { .. })))
    }

    /// Whether `local` owns every value it is given: a call's result, or an
    /// aggregate, a constant, or a copy of another such local.
    fn owned(&self, local: Local, seen: &mut HashSet<Local>) -> bool {
        if local.0 <= self.arity {
            return false;
        }
        if !seen.insert(local) {
            return true;
        }
        self.of(local).iter().all(|definition| match definition {
            Definition::Value(rvalue) => match rvalue {
                Rvalue::Aggregate { .. } | Rvalue::Use(Operand::Const(_)) => true,
                Rvalue::Use(Operand::Copy(from)) => {
                    from.projection.is_empty() && self.owned(from.local, seen)
                        || self.built_part(from)
                }
                Rvalue::CallIntrinsic { name, .. } => *name == "gos_rt_result_new",
                _ => false,
            },
            Definition::Call(callee) => !answers_lent(callee),
            Definition::Moved => true,
            Definition::Other => false,
        })
    }

    /// Whether `local` may name a value something else owns: a parameter, a
    /// field, a payload, or an element, read where it lies.
    fn lent(&self, local: Local, seen: &mut HashSet<Local>) -> bool {
        if (1..=self.arity).contains(&local.0) {
            return true;
        }
        if !seen.insert(local) {
            return false;
        }
        self.of(local).iter().any(|definition| match definition {
            Definition::Value(Rvalue::Use(Operand::Copy(from))) => {
                !from.projection.is_empty() || self.lent(from.local, seen)
            }
            Definition::Value(Rvalue::CallIntrinsic { name, .. }) => is_lent_read(name),
            Definition::Call(callee) => answers_lent(callee),
            Definition::Value(_) | Definition::Moved | Definition::Other => false,
        })
    }
}

/// Whether `callee` returns a value its argument still owns.
fn answers_lent(callee: &Operand) -> bool {
    matches!(
        callee,
        Operand::Const(ConstValue::Str(name))
            if crate::lower::helpers::returns_borrowed_pointer(name)
    )
}

/// The place `stmt` retains, or replaces with a copy of its table.
fn retained_place(stmt: &Statement) -> Option<&Place> {
    match &stmt.kind {
        StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } if name.contains("retain") || name.ends_with("_field_clone") => match args.first() {
            Some(Operand::Copy(place)) => Some(place),
            _ => None,
        },
        _ => None,
    }
}

/// The places `stmt` copies, each with the place it copies it to: a plain copy
/// is one, and an aggregate one per operand.
fn copies_of(stmt: &Statement) -> Vec<(Place, &Place)> {
    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
        return Vec::new();
    };
    match rvalue {
        Rvalue::Use(Operand::Copy(from)) => vec![(place.clone(), from)],
        Rvalue::Aggregate { operands, .. } => (0u32..)
            .zip(operands)
            .filter_map(|(field, value)| match value {
                Operand::Copy(from) => {
                    let mut to = place.clone();
                    to.projection.push(Projection::Field(field));
                    Some((to, from))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Whether `stmt` reads a payload or a captured value where it lies.
fn reads_lent(stmt: &Statement) -> bool {
    matches!(
        &stmt.kind,
        StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, .. },
            ..
        } if is_lent_read(name)
    )
}

/// The intrinsics that return a value their argument still owns.
fn is_lent_read(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_result_payload" | "gos_rt_result_payload_i128" | "gos_load"
    )
}

/// The values each statement moves into the return slot.
fn collect_returned(
    body: &Body,
    tcx: &TyCtxt,
    pad_code: &HashSet<BlockId>,
    origins: &Origins<'_>,
) -> Vec<Returned> {
    let mut returned = Vec::new();
    let fields = crate::value_ownership_fields(tcx, body.locals[0].ty);
    if fields.is_empty() {
        return returned;
    }
    let mut owned: HashMap<Local, bool> = HashMap::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        if pad_code.contains(&block.id) {
            continue;
        }
        for (si, stmt) in block.stmts.iter().enumerate() {
            for (to, from) in copies_of(stmt) {
                if to.local != Local(0)
                    || !fields_only(&to)
                    || from.local == Local(0)
                    || !fields_only(from)
                {
                    continue;
                }
                for field in &fields {
                    let mut slot = Place::local(Local(0));
                    slot.projection
                        .extend(field.path.iter().map(|&index| Projection::Field(index)));
                    if !replaces(&to, &slot) || empty_value_for(field.release).is_none() {
                        continue;
                    }
                    let mut held = from.clone();
                    held.projection
                        .extend_from_slice(&slot.projection[to.projection.len()..]);
                    let moved = zeroed_after(block, si, &held)
                        || (origins.built_part(from)
                            || from.projection.is_empty()
                                && *owned.entry(from.local).or_insert_with(|| {
                                    origins.owned(from.local, &mut HashSet::new())
                                }))
                            && !retained_later(body, bi, si, &slot);
                    if !moved {
                        continue;
                    }
                    let kinds: Vec<Operand> = field
                        .carrier
                        .into_iter()
                        .flat_map(|(ok, err)| [ok, err])
                        .map(|kind| Operand::Const(ConstValue::Int(i128::from(kind))))
                        .collect();
                    returned.push(Returned {
                        block: bi,
                        stmt: si,
                        release: release_at(held, field.release, &kinds),
                        slot: release_at(slot, field.release, &kinds),
                    });
                }
            }
        }
    }
    returned
}

/// Whether some path from after statement `si` of block `bi` retains `place`
/// before writing it again: until then the value there is only a view.
fn retained_later(body: &Body, bi: usize, si: usize, place: &Place) -> bool {
    let mut seen = vec![false; body.blocks.len()];
    let mut pending = vec![(bi, si + 1)];
    while let Some((at, from)) = pending.pop() {
        let block = &body.blocks[at];
        let mut written = false;
        for stmt in &block.stmts[from..] {
            if retained_place(stmt) == Some(place) {
                return true;
            }
            if written_places(stmt).iter().any(|to| replaces(to, place)) {
                written = true;
                break;
            }
        }
        if written {
            continue;
        }
        for succ in successors(&block.terminator) {
            let succ = succ.as_u32() as usize;
            if !std::mem::replace(&mut seen[succ], true) {
                pending.push((succ, 0));
            }
        }
    }
    false
}

/// For each release, whether the body retains its place.
fn retained_places(body: &Body, pad_code: &HashSet<BlockId>, releases: &[Release]) -> Vec<bool> {
    let places: Vec<&Place> = body
        .blocks
        .iter()
        .filter(|block| !pad_code.contains(&block.id))
        .flat_map(|block| &block.stmts)
        .filter_map(retained_place)
        .collect();
    releases
        .iter()
        .map(|release| places.contains(&&release.place))
        .collect()
}

/// The writes that give a place a value it only owns from a later retain on.
fn collect_lent(
    body: &Body,
    pad_code: &HashSet<BlockId>,
    origins: &Origins<'_>,
    returned: &[Returned],
    releases: &[Release],
) -> Vec<Vec<Vec<usize>>> {
    let retained: Vec<bool> = retained_places(body, pad_code, releases)
        .into_iter()
        .zip(releases)
        .map(|(retained, release)| retained || release.place.local == Local(0))
        .collect();
    let mut lent: Vec<Vec<Vec<usize>>> = body
        .blocks
        .iter()
        .map(|block| vec![Vec::new(); block.stmts.len() + 1])
        .collect();
    if !retained.contains(&true) {
        return lent;
    }
    for (bi, block) in body.blocks.iter().enumerate() {
        if pad_code.contains(&block.id) {
            continue;
        }
        for (i, release) in releases.iter().enumerate().filter(|(i, _)| retained[*i]) {
            for (si, stmt) in block.stmts.iter().enumerate() {
                if reads_lent(stmt)
                    && written_places(stmt)
                        .iter()
                        .any(|to| replaces(to, &release.place))
                {
                    lent[bi][si].push(i);
                }
                for (to, from) in copies_of(stmt) {
                    if !replaces(&to, &release.place) {
                        continue;
                    }
                    if !fields_only(from) {
                        lent[bi][si].push(i);
                        continue;
                    }
                    let mut held = from.clone();
                    held.projection
                        .extend_from_slice(&release.place.projection[to.projection.len()..]);
                    let shared = block.stmts[..si]
                        .iter()
                        .any(|earlier| retained_place(earlier) == Some(&held));
                    let owned = shared
                        || if to.local == Local(0) {
                            returned.iter().any(|value| {
                                (value.block, value.stmt) == (bi, si)
                                    && value.slot.place == release.place
                            })
                        } else {
                            zeroed_after(block, si, &held)
                                || from.projection.is_empty()
                                    && !origins.lent(from.local, &mut HashSet::new())
                        };
                    if !owned {
                        lent[bi][si].push(i);
                    }
                }
            }
            if let Terminator::Call {
                callee,
                destination,
                ..
            } = &block.terminator
                && replaces(destination, &release.place)
                && answers_lent(callee)
            {
                lent[bi][block.stmts.len()].push(i);
            }
        }
    }
    lent
}

/// Adds a release for each place whose value the body releases only after
/// moving it to another place. The body makes none of these: a fault before the
/// move does.
fn add_moved_sources(
    body: &Body,
    pad_code: &HashSet<BlockId>,
    transfers: &[Transfer],
    releases: &mut Vec<Release>,
) {
    let borrowed = borrowed_locals(body, pad_code);
    let mut next = 0;
    while next < releases.len() {
        let release = releases[next].clone();
        next += 1;
        let Rvalue::CallIntrinsic { name, args } = &release.rvalue else {
            continue;
        };
        if empty_value_for(name).is_none() {
            continue;
        }
        let mut sources: Vec<Place> = Vec::new();
        for (bi, block) in body.blocks.iter().enumerate() {
            if pad_code.contains(&block.id) {
                continue;
            }
            for (si, stmt) in block.stmts.iter().enumerate() {
                if let StatementKind::Assign {
                    place: to,
                    rvalue: Rvalue::Use(Operand::Copy(from)),
                } = &stmt.kind
                    && from.local != to.local
                    && fields_only(to)
                    && fields_only(from)
                    && replaces(to, &release.place)
                {
                    let mut held = from.clone();
                    held.projection
                        .extend_from_slice(&release.place.projection[to.projection.len()..]);
                    if from.local != Local(0) && zeroed_after(&body.blocks[bi], si, &held) {
                        sources.push(held);
                    }
                }
            }
        }
        sources.extend(
            transfers
                .iter()
                .filter(|transfer| replaces(&transfer.to, &release.place))
                .map(|transfer| transfer.source_of(&release.place)),
        );
        for place in sources {
            // See [`collect_releases`] on a `json::Value` lent by `&mut`.
            let lent_json = matches!(*name, "gos_rt_json_free" | "gos_rt_json_field_release")
                && borrowed.contains(&place.local);
            if lent_json || releases.iter().any(|known| known.place == place) {
                continue;
            }
            releases.push(release_at(place, name, &args[1..]));
        }
    }
}

/// Whether every path from each block ends in a panic. A loop that never
/// exits is not such a block.
fn doomed_blocks(body: &Body, pad_code: &HashSet<BlockId>) -> Vec<bool> {
    let mut doomed = vec![false; body.blocks.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for (bi, block) in body.blocks.iter().enumerate().rev() {
            if doomed[bi] || pad_code.contains(&block.id) {
                continue;
            }
            let ends = match &block.terminator {
                Terminator::Panic { .. } | Terminator::Call { target: None, .. } => true,
                terminator => {
                    let next = successors(terminator);
                    !next.is_empty() && next.iter().all(|to| doomed[to.as_u32() as usize])
                }
            };
            if ends {
                doomed[bi] = true;
                changed = true;
            }
        }
    }
    doomed
}

/// The locals each local of `body` is copied from.
fn copy_sources(body: &Body) -> HashMap<Local, Vec<Local>> {
    let mut sources: HashMap<Local, Vec<Local>> = HashMap::new();
    for stmt in body.blocks.iter().flat_map(|block| &block.stmts) {
        for (to, from) in copies_of(stmt) {
            sources.entry(to.local).or_default().push(from.local);
        }
    }
    sources
}

/// Whether `callee` builds a text out of its arguments, which it only reads.
fn builds_text(callee: &Operand) -> bool {
    matches!(
        callee,
        Operand::Const(ConstValue::Str(name))
            if matches!(name.as_str(), "__concat" | "__debug" | "__fmt_prec" | "gos_rt_debug_quote_str")
    )
}

/// Adds a release for each value only a path that leads to a panic holds: a
/// text built there, such as the panic's message, and a value moved there
/// out of a place that is released.
fn add_doomed_values(
    body: &Body,
    tcx: &TyCtxt,
    pad_code: &HashSet<BlockId>,
    releases: &mut Vec<Release>,
) {
    let mut found = Vec::new();
    for (block, doomed) in body.blocks.iter().zip(doomed_blocks(body, pad_code)) {
        if !doomed {
            continue;
        }
        for (si, stmt) in block.stmts.iter().enumerate() {
            for (to, from) in copies_of(stmt) {
                found.extend(
                    releases
                        .iter()
                        .filter(|known| {
                            replaces(from, &known.place) && zeroed_after(block, si, &known.place)
                        })
                        .filter_map(|known| {
                            let Rvalue::CallIntrinsic { name, args } = &known.rvalue else {
                                return None;
                            };
                            let mut held = to.clone();
                            held.projection.extend_from_slice(
                                &known.place.projection[from.projection.len()..],
                            );
                            Some(release_at(held, name, &args[1..]))
                        }),
                );
            }
        }
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
            && builds_text(callee)
            && destination.projection.is_empty()
            && matches!(
                tcx.kind_of(body.locals[destination.local.0 as usize].ty),
                TyKind::String
            )
        {
            found.push(release_at(
                destination.clone(),
                "gos_rt_str_free_typed",
                &[],
            ));
        }
    }
    for release in found {
        if !releases.iter().any(|known| known.place == release.place) {
            releases.push(release);
        }
    }
}

/// Removes the releases from `own` on whose place is behind a reference, a
/// list element's address, or a counted handle: the variable, the list, or the
/// counted value releases it.
fn drop_borrowed_additions(body: &Body, tcx: &TyCtxt, releases: &mut Vec<Release>, own: usize) {
    let added = releases.split_off(own);
    releases.extend(added.into_iter().filter(|release| {
        let root = body.locals[release.place.local.0 as usize].ty;
        match tcx.kind_of(root) {
            TyKind::Ref { .. } => false,
            // An address in a word. A handle in a word has no projection.
            TyKind::Int(_) => release.place.projection.is_empty(),
            // The last release of a counted value releases its fields.
            _ => release.place.projection.is_empty() || !tcx.is_rc_managed(root),
        }
    }));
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

    /// For each block that every path leaves by a panic, the releases of the
    /// values the frame owns on entry. No release follows such a block, so
    /// what it owns is read from the edges into it: the paths beside it that
    /// go on release those same values.
    fn doomed_entry_sets(&self, body: &Body, entry: &[Set]) -> Vec<Option<Set>> {
        let doomed = doomed_blocks(body, self.pad_code);
        let mut owned: Vec<Option<Set>> = vec![None; body.blocks.len()];
        // Doomed blocks form no cycle, so each pass settles at least one more.
        let mut changed = doomed.contains(&true);
        while changed {
            changed = false;
            let mut next: Vec<Option<Set>> = vec![None; body.blocks.len()];
            for (bi, block) in body.blocks.iter().enumerate() {
                if self.pad_code.contains(&block.id) {
                    continue;
                }
                let leaves = if doomed[bi] {
                    let Some(mut set) = owned[bi].clone() else {
                        continue;
                    };
                    for (si, stmt) in block.stmts.iter().enumerate() {
                        self.pass_doomed_stmt(&mut set, bi, si, stmt);
                    }
                    self.pass_doomed_terminator(&mut set, &block.terminator);
                    set
                } else {
                    self.after_block(block, entry)
                };
                for succ in successors(&block.terminator) {
                    let succ = succ.as_u32() as usize;
                    if !doomed[succ] {
                        continue;
                    }
                    match &mut next[succ] {
                        Some(set) => set.intersect_with(&leaves),
                        none => *none = Some(leaves.clone()),
                    }
                }
            }
            if next != owned {
                owned = next;
                changed = true;
            }
        }
        owned
    }

    /// The values still owned after `stmt` in a block that ends in a panic. A
    /// value the statement releases, replaces, or may hand to another holder is
    /// left out.
    fn pass_doomed_stmt(&self, owned: &mut Set, block: usize, index: usize, stmt: &Statement) {
        if self.read_back.contains(&(block, index)) || retained_place(stmt).is_some() {
            return;
        }
        for place in written_places(stmt) {
            self.kill(owned, place);
        }
        for &(to, from) in &self.moved[block][index] {
            if owned.contains(from) {
                owned.remove(from);
                owned.insert(to);
            }
        }
        let StatementKind::Assign { place, rvalue } = &stmt.kind else {
            return;
        };
        // A copy is another name for the value, which `hand_over` follows back.
        let only_reads = matches!(
            rvalue,
            Rvalue::Use(_)
                | Rvalue::BinaryOp { .. }
                | Rvalue::CallIntrinsic {
                    name: "gos_rt_result_disc",
                    ..
                }
        );
        if only_reads && place.projection.is_empty() {
            return;
        }
        crate::lower::flat_carriers::rvalue_operands(rvalue, &mut |operand| {
            self.hand_over(owned, operand);
        });
        if let Rvalue::Ref { place, .. } = rvalue {
            self.hand_over(owned, &Operand::Copy(place.clone()));
        }
    }

    /// [`Self::pass_doomed_stmt`] for a terminator that goes on to a block.
    /// Building a message reads its parts and returns a new text, which the frame frees.
    fn pass_doomed_terminator(&self, owned: &mut Set, terminator: &Terminator) {
        let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = terminator
        else {
            return;
        };
        let builds_text = builds_text(callee);
        if !builds_text {
            for arg in args {
                self.hand_over(owned, arg);
            }
        }
        self.kill(owned, destination);
        if builds_text && let Some(i) = self.releases.iter().position(|r| r.place == *destination) {
            owned.insert(i);
        }
    }

    /// Leaves out of `owned` the values `operand` reaches, by its name or
    /// by that of a place it was copied from.
    fn hand_over(&self, owned: &mut Set, operand: &Operand) {
        let Operand::Copy(from) = operand else {
            return;
        };
        let mut reached = vec![from.local];
        let mut next = 0;
        while let Some(&local) = reached.get(next) {
            next += 1;
            for &source in self.copied_from.get(&local).into_iter().flatten() {
                if !reached.contains(&source) {
                    reached.push(source);
                }
            }
        }
        for (i, release) in self.releases.iter().enumerate() {
            if reached.contains(&release.place.local) {
                owned.remove(i);
            }
        }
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
        let doomed = self.doomed_entry_sets(body, entry);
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
            if let Some(owned) = &doomed[bi] {
                let mut owned = owned.clone();
                for (si, stmt) in block.stmts.iter().enumerate() {
                    before[si].union_with(&owned);
                    self.pass_doomed_stmt(&mut owned, bi, si, stmt);
                }
                before_term.union_with(&owned);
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
                self.hold_stmt(&mut holding, bi, si, stmt);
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
/// `keeps_variables_in_registers` says the backend reads a variable passed as
/// `&mut` back only when the call returns; see `collect_releases`.
pub fn add_unwind_releases(body: &mut Body, tcx: &TyCtxt, keeps_variables_in_registers: bool) {
    let markers = crate::lower::mark_iterators_passed_on(body, tcx);
    add_releases(body, tcx, keeps_variables_in_registers);
    crate::lower::remove_marker_releases(body, &markers);
}

fn add_releases(body: &mut Body, tcx: &TyCtxt, keeps_variables_in_registers: bool) {
    let Some(i64_ty) = tcx.interned(&TyKind::Int(IntTy::I64)) else {
        return;
    };
    let existing = UnwindPads::of(body);
    let pad_code = existing
        .as_ref()
        .map(|pads| pads.pad_code.clone())
        .unwrap_or_default();
    let (mut releases, made) = collect_releases(body, &pad_code, keeps_variables_in_registers);
    let read_back = if keeps_variables_in_registers {
        HashSet::new()
    } else {
        read_back_statements(body, &pad_code)
    };
    let origins = Origins::new(body, &pad_code);
    let transfers = collect_transfers(body, &pad_code, &origins);
    let returned = collect_returned(body, tcx, &pad_code, &origins);
    let own = releases.len();
    let lent_json = borrowed_locals(body, &pad_code);
    add_returned_releases(&mut releases, &returned, &lent_json);
    add_moved_sources(body, &pad_code, &transfers, &mut releases);
    add_doomed_values(body, tcx, &pad_code, &mut releases);
    drop_borrowed_additions(body, tcx, &mut releases, own);
    if releases.is_empty() {
        return;
    }
    let copied_from = copy_sources(body);
    let first = Analysis {
        releases: &releases,
        made,
        moved: collect_moves(body, &transfers, &returned, &releases),
        lent: collect_lent(body, &pad_code, &origins, &returned, &releases),
        pad_code: &pad_code,
        copied_from: &copied_from,
        read_back: &read_back,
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
        moved: collect_moves(body, &transfers, &returned, &releases),
        lent: collect_lent(body, &pad_code, &origins, &returned, &releases),
        pad_code: &pad_code,
        copied_from: &copied_from,
        read_back: &read_back,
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
    let added = order
        .iter()
        .filter(|&&old| old >= own)
        .map(|&old| &releases[renumbered[old]]);
    empty_added_places(body, tcx, added);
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

/// Empties, at the start of `body`, each place that `added` releases and the
/// body's code does not empty before its first use.
fn empty_added_places<'r>(body: &mut Body, tcx: &TyCtxt, added: impl Iterator<Item = &'r Release>) {
    let entry = body.blocks[0].span;
    for release in added {
        let Rvalue::CallIntrinsic { name, .. } = &release.rvalue else {
            continue;
        };
        // A parameter has its value from the start.
        if (1..=body.arity).contains(&release.place.local.0) {
            continue;
        }
        let Some(empty) = empty_value_for(name) else {
            continue;
        };
        let assign = |place: Place, rvalue: Rvalue| Statement {
            kind: StatementKind::Assign { place, rvalue },
            span: entry,
            inlined: None,
        };
        let path: Vec<u32> = release
            .place
            .projection
            .iter()
            .filter_map(|step| match step {
                Projection::Field(index) => Some(*index),
                _ => None,
            })
            .collect();
        let ty = body.locals[release.place.local.0 as usize].ty;
        // An empty `Option` is two words, which a field takes from a local.
        let stmts = match (&empty, crate::lower::helpers::field_ty_at(tcx, ty, &path)) {
            (Rvalue::CallIntrinsic { .. }, Some(field)) if !path.is_empty() => {
                let none = push_local(body, field, "");
                vec![
                    assign(Place::local(none), empty),
                    assign(
                        release.place.clone(),
                        Rvalue::Use(Operand::Copy(Place::local(none))),
                    ),
                ]
            }
            _ => vec![assign(release.place.clone(), empty)],
        };
        body.blocks[0].stmts.splice(0..0, stmts);
    }
}

/// Adds the releases of the values `returned` that `releases` does not cover.
fn add_returned_releases(
    releases: &mut Vec<Release>,
    returned: &[Returned],
    lent_json: &HashSet<Local>,
) {
    for release in returned
        .iter()
        .flat_map(|value| [&value.slot, &value.release])
    {
        let json = matches!(
            &release.rvalue,
            Rvalue::CallIntrinsic {
                name: "gos_rt_json_free" | "gos_rt_json_field_release",
                ..
            }
        );
        // See [`collect_releases`] on a `json::Value` lent by `&mut`.
        if json && lent_json.contains(&release.place.local)
            || releases.iter().any(|known| known.place == release.place)
        {
            continue;
        }
        releases.push(release.clone());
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
