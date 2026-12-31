//! Uniqueness inference over reference-counted handles.
//!
//! A local is [`Uniqueness::Unique`] at a program point when the object it
//! holds, and everything that object reaches, is observable through that
//! local alone: no other live local, field, container, global, closure
//! environment, or goroutine can read it, and no reference to the local is
//! live. A unique value can be handed to a new holder instead of copied, and
//! the share it carries can move with it instead of being retained and
//! released around the handoff.
//!
//! Retains and releases are bookkeeping for holders made elsewhere, so the
//! analysis reads neither as creating or ending an observer. What makes a
//! second observer is the copy, store, aggregate, capture, or call that hands
//! the handle on, and that is what the transfer functions model. A local
//! whose only remaining mentions are its own releases is dead: a copy out of
//! it is a move, the destination inherits its state, and the local itself
//! becomes shared, since its handle now also lives elsewhere.
//!
//! The analysis may only over-approximate sharing. Reporting a unique value
//! as shared costs a copy or a count adjustment; reporting a shared value as
//! unique lets a pass free or mutate memory another holder still reads.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use gossamer_resolve::DefId;
use gossamer_types::{Ty, TyCtxt, TyKind};

use crate::ir::{
    BasicBlock, BlockId, Body, ConstValue, Local, Operand, Place, Projection, Rvalue, Statement,
    StatementKind, Terminator,
};

/// How many observers a local's object has at a program point.
///
/// Ordered by how much a pass may assume: a join takes the larger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Uniqueness {
    /// The local is the only observer of its object.
    Unique,
    /// The local is the only holder, but a reference to it is live.
    Borrowed,
    /// Another holder may observe the object.
    Shared,
}

/// A program point: before statement `stmt` of `block`, or before the
/// block's terminator when `stmt` is the statement count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    /// The block holding the point.
    pub block: BlockId,
    /// The statement index within the block.
    pub stmt: usize,
}

/// What a call does with its arguments and result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallSummary {
    /// Per parameter: whether the callee may keep a handle to the argument
    /// past the call.
    pub retains: Vec<bool>,
    /// Whether the value the callee answers is observable only through the
    /// caller's destination.
    pub returns_unique: bool,
    /// Whether the value the callee answers is observable only through the
    /// caller's destination when every argument the callee may keep was
    /// observable only through that argument: a function that answers its
    /// own parameter answers a value as unique as the one it was handed.
    pub returns_unique_arguments: bool,
}

impl CallSummary {
    /// The starting point of a fixed-point iteration: a callee that keeps
    /// nothing and answers a fresh value.
    fn optimistic(arity: usize) -> Self {
        Self {
            retains: vec![false; arity],
            returns_unique: true,
            returns_unique_arguments: true,
        }
    }

    /// Widens `self` by `other`: a parameter either may retain stays
    /// retained, and a result either may share stays shared.
    fn widen(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for (mine, theirs) in self.retains.iter_mut().zip(&other.retains) {
            if *theirs && !*mine {
                *mine = true;
                changed = true;
            }
        }
        if self.returns_unique && !other.returns_unique {
            self.returns_unique = false;
            changed = true;
        }
        if self.returns_unique_arguments && !other.returns_unique_arguments {
            self.returns_unique_arguments = false;
            changed = true;
        }
        changed
    }
}

/// Call summaries for every function in a program, keyed by the name a call
/// site spells.
#[derive(Clone, Debug, Default)]
pub struct CallSummaries {
    by_name: HashMap<String, CallSummary>,
    name_of_def: HashMap<DefId, String>,
}

impl CallSummaries {
    /// Summaries for `bodies`, computed callees first. A recursive group
    /// starts from the optimistic summary and widens until no member's
    /// summary changes.
    #[must_use]
    pub fn compute(bodies: &[Body], tcx: &TyCtxt) -> Self {
        let mut summaries = Self {
            by_name: HashMap::new(),
            name_of_def: bodies
                .iter()
                .filter_map(|body| body.def.map(|def| (def, body.name.clone())))
                .collect(),
        };
        let index: HashMap<&str, usize> = bodies
            .iter()
            .enumerate()
            .map(|(i, body)| (body.name.as_str(), i))
            .collect();
        let edges: Vec<Vec<usize>> = bodies
            .iter()
            .map(|body| {
                let mut out: Vec<usize> = callee_names(body, &summaries.name_of_def)
                    .into_iter()
                    .filter_map(|name| index.get(name.as_str()).copied())
                    .collect();
                out.sort_unstable();
                out.dedup();
                out
            })
            .collect();
        for group in strongly_connected_components(&edges) {
            for &member in &group {
                let body = &bodies[member];
                summaries.by_name.insert(
                    body.name.clone(),
                    CallSummary::optimistic(body.arity as usize),
                );
            }
            loop {
                let mut changed = false;
                for &member in &group {
                    let body = &bodies[member];
                    let computed = summarize(body, tcx, &summaries);
                    if let Some(current) = summaries.by_name.get_mut(&body.name) {
                        changed |= current.widen(&computed);
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        summaries
    }

    /// The summary for a call through `callee`, or `None` when the callee is
    /// not a function of the program (a runtime helper or a dynamic call).
    #[must_use]
    pub fn get(&self, callee: &Operand) -> Option<&CallSummary> {
        match callee {
            Operand::Const(ConstValue::Str(name)) => self.by_name.get(name),
            Operand::FnRef { def, .. } => self
                .name_of_def
                .get(def)
                .and_then(|name| self.by_name.get(name)),
            _ => None,
        }
    }
}

/// The names of the program functions `body` calls.
fn callee_names(body: &Body, name_of_def: &HashMap<DefId, String>) -> Vec<String> {
    body.blocks
        .iter()
        .filter_map(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                ..
            } => Some(name.clone()),
            Terminator::Call {
                callee: Operand::FnRef { def, .. },
                ..
            } => name_of_def.get(def).cloned(),
            _ => None,
        })
        .collect()
}

/// Strongly connected components of the graph `edges`, each component
/// listed after every component it reaches.
#[must_use]
pub fn strongly_connected_components(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    const UNVISITED: usize = usize::MAX;
    let n = edges.len();
    let mut index = vec![UNVISITED; n];
    let mut low = vec![0; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut out: Vec<Vec<usize>> = Vec::new();
    let mut next = 0;
    for root in 0..n {
        if index[root] != UNVISITED {
            continue;
        }
        // Each frame is a node and the position of the next edge to follow.
        let mut frames: Vec<(usize, usize)> = vec![(root, 0)];
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(frame) = frames.last_mut() {
            let node = frame.0;
            if let Some(&succ) = edges[node].get(frame.1) {
                frame.1 += 1;
                if index[succ] == UNVISITED {
                    index[succ] = next;
                    low[succ] = next;
                    next += 1;
                    stack.push(succ);
                    on_stack[succ] = true;
                    frames.push((succ, 0));
                } else if on_stack[succ] {
                    low[node] = low[node].min(index[succ]);
                }
                continue;
            }
            frames.pop();
            if let Some(&(parent, _)) = frames.last() {
                low[parent] = low[parent].min(low[node]);
            }
            if low[node] == index[node] {
                let mut group = Vec::new();
                while let Some(member) = stack.pop() {
                    on_stack[member] = false;
                    group.push(member);
                    if member == node {
                        break;
                    }
                }
                out.push(group);
            }
        }
    }
    out
}

/// The summary of `body` given the summaries of what it calls.
fn summarize(body: &Body, tcx: &TyCtxt, summaries: &CallSummaries) -> CallSummary {
    // Only a tracked return value needs the dataflow; every other body
    // answers a value with no handle to share.
    let answers_unique = |parameters: Base| {
        let facts = analyze_from(body, tcx, summaries, parameters);
        body.blocks.iter().all(|block| {
            !matches!(block.terminator, Terminator::Return)
                || facts.at(
                    Point {
                        block: block.id,
                        stmt: block.stmts.len(),
                    },
                    Local::RETURN,
                ) == Uniqueness::Unique
        })
    };
    let untracked = body.locals.first().is_none_or(|decl| !tracks(tcx, decl.ty));
    let returns_unique = untracked || answers_unique(Base::Shared);
    let returns_unique_arguments = returns_unique || answers_unique(Base::Unique);
    let retains = (1..=body.arity)
        .map(|param| param_escapes(body, tcx, summaries, Local(param)))
        .collect();
    CallSummary {
        retains,
        returns_unique,
        returns_unique_arguments,
    }
}

/// Whether `body` may keep a handle to parameter `param` past the call: any
/// mention of it other than a read that answers a scalar or a call that keeps
/// no handle.
fn param_escapes(body: &Body, tcx: &TyCtxt, summaries: &CallSummaries, param: Local) -> bool {
    let ty = body.local_ty(param);
    if !tracks(tcx, ty) {
        return false;
    }
    let reads_scalar = |place: &Place| {
        place.local == param && place_ty(tcx, body, place).is_some_and(|t| !tracks(tcx, t))
    };
    let names = |op: &Operand| matches!(op, Operand::Copy(p) if place_mentions(p, param));
    for block in &body.blocks {
        for stmt in &block.stmts {
            let escapes = match &stmt.kind {
                StatementKind::Assign { place, rvalue } => {
                    place_mentions(place, param)
                        || match rvalue {
                            Rvalue::Use(Operand::Copy(p)) | Rvalue::Cast { operand: Operand::Copy(p), .. } => {
                                place_mentions(p, param) && !reads_scalar(p)
                            }
                            Rvalue::Use(_) | Rvalue::Cast { .. } | Rvalue::StaticLoad(_) => false,
                            Rvalue::Len(_) => false,
                            Rvalue::BinaryOp { lhs, rhs, .. } => [lhs, rhs].into_iter().any(|op| {
                                matches!(op, Operand::Copy(p) if place_mentions(p, param) && !reads_scalar(p))
                            }),
                            Rvalue::UnaryOp { operand, .. } => {
                                matches!(operand, Operand::Copy(p) if place_mentions(p, param) && !reads_scalar(p))
                            }
                            Rvalue::Aggregate { operands, .. } => operands.iter().any(|op| {
                                matches!(op, Operand::Copy(p) if place_mentions(p, param) && !reads_scalar(p))
                            }),
                            Rvalue::Repeat { value, .. } => names(value),
                            Rvalue::Ref { place, .. } => place_mentions(place, param),
                            Rvalue::CallIntrinsic { name, args } => {
                                args.iter().enumerate().any(|(i, op)| {
                                    names(op) && !runtime_arg_kept_no_handle(name, i)
                                })
                            }
                        }
                }
                StatementKind::StaticStore { value, .. } => names(value),
                StatementKind::SetDiscriminant { place, .. } => place_mentions(place, param),
                StatementKind::IterSource { dst, source, .. } => {
                    place_mentions(dst, param) || names(source)
                }
                StatementKind::IterAdapter {
                    dst,
                    upstream,
                    closure_or_arg,
                    ..
                } => {
                    place_mentions(dst, param)
                        || place_mentions(upstream, param)
                        || closure_or_arg.as_ref().is_some_and(names)
                }
                _ => false,
            };
            if escapes {
                return true;
            }
        }
        let escapes = match &block.terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                place_mentions(destination, param)
                    || names(callee)
                    || args.iter().enumerate().any(|(i, op)| {
                        let Operand::Copy(p) = op else {
                            return false;
                        };
                        if !place_mentions(p, param) || reads_scalar(p) {
                            return false;
                        }
                        match (summaries.get(callee), callee) {
                            (Some(summary), _) => summary.retains.get(i).copied().unwrap_or(true),
                            (None, Operand::Const(ConstValue::Str(name))) => {
                                !runtime_arg_kept_no_handle(name, i)
                            }
                            (None, _) => true,
                        }
                    })
            }
            Terminator::Drop { place, .. } => place_mentions(place, param),
            _ => false,
        };
        if escapes {
            return true;
        }
    }
    false
}

/// Per-body uniqueness facts, answered at any program point.
pub struct UniquenessFacts<'b> {
    body: &'b Body,
    tcx: &'b TyCtxt,
    summaries: &'b CallSummaries,
    entry: Vec<State>,
    liveness: Liveness,
    goroutine_shared: Vec<bool>,
    walked: crate::ownership::WalkedVecs,
}

impl UniquenessFacts<'_> {
    /// The uniqueness of `local` just before `point`.
    #[must_use]
    pub fn at(&self, point: Point, local: Local) -> Uniqueness {
        let li = local.0 as usize;
        let Some(decl) = self.body.locals.get(li) else {
            return Uniqueness::Shared;
        };
        if decl.region
            || self.goroutine_shared.get(li).copied().unwrap_or(true)
            || !tracks(self.tcx, decl.ty)
        {
            return Uniqueness::Shared;
        }
        let state = self.state_before(point);
        if state.base_of(local) == Base::Shared {
            return Uniqueness::Shared;
        }
        let bi = point.block.0 as usize;
        let borrowed = state.borrowers.get(&local.0).is_some_and(|refs| {
            refs.iter()
                .any(|r| self.liveness.live_before(bi, point.stmt, Local(*r)))
        });
        if borrowed || self.walked.contains(local) {
            Uniqueness::Borrowed
        } else {
            Uniqueness::Unique
        }
    }

    /// Whether `local` is read after `point` by anything other than its own
    /// releases. A release of a local no one reads again is where its share
    /// ends, not an observer of its object.
    #[must_use]
    pub fn live_after(&self, point: Point, local: Local) -> bool {
        self.liveness
            .live_after(point.block.0 as usize, point.stmt, local)
    }

    /// Whether `local` is read on entry to `block`.
    #[must_use]
    pub fn live_on_entry(&self, block: BlockId, local: Local) -> bool {
        self.liveness.live_in[block.0 as usize].contains(local)
    }

    /// Whether any reference to `local` may be taken in this body.
    #[must_use]
    pub fn has_borrowers(&self, local: Local) -> bool {
        self.entry
            .iter()
            .any(|state| state.borrowers.get(&local.0).is_some_and(|r| !r.is_empty()))
            || self.body.blocks.iter().any(|block| {
                block.stmts.iter().any(|stmt| {
                    matches!(
                        &stmt.kind,
                        StatementKind::Assign { rvalue: Rvalue::Ref { place, .. }, .. }
                            if place.local == local
                    )
                })
            })
    }

    fn state_before(&self, point: Point) -> State {
        let bi = point.block.0 as usize;
        let block = &self.body.blocks[bi];
        let mut state = self.entry[bi].clone();
        let transfer = Transfer {
            body: self.body,
            tcx: self.tcx,
            summaries: self.summaries,
        };
        for (si, stmt) in block.stmts.iter().enumerate().take(point.stmt) {
            transfer.statement(&mut state, stmt, &self.liveness.after(bi, si));
        }
        state
    }
}

/// Computes [`UniquenessFacts`] for `body`.
#[must_use]
pub fn analyze<'b>(
    body: &'b Body,
    tcx: &'b TyCtxt,
    summaries: &'b CallSummaries,
) -> UniquenessFacts<'b> {
    analyze_from(body, tcx, summaries, Base::Shared)
}

/// [`analyze`] with every by-value parameter in state `parameters` on entry.
/// A reference parameter names a place of the caller's, so it is always
/// shared.
fn analyze_from<'b>(
    body: &'b Body,
    tcx: &'b TyCtxt,
    summaries: &'b CallSummaries,
    parameters: Base,
) -> UniquenessFacts<'b> {
    let n_locals = body.locals.len();
    let n_blocks = body.blocks.len();
    let liveness = Liveness::compute(body, tcx);
    let share = crate::ownership::ShareFacts::compute(body);
    let goroutine_shared = (0..n_locals)
        .map(|i| share.is_goroutine_shared(Local(u32::try_from(i).unwrap_or(u32::MAX))))
        .collect();
    let slots = Slots::of(body, tcx);
    let mut start = State::new(&slots);
    for param in 1..=body.arity as usize {
        if param < n_locals {
            let reference = matches!(tcx.kind_of(body.locals[param].ty), TyKind::Ref { .. });
            start.set(
                Local(u32::try_from(param).unwrap_or(u32::MAX)),
                if reference { Base::Shared } else { parameters },
            );
        }
    }
    let mut entry: Vec<Option<State>> = vec![None; n_blocks];
    if n_blocks > 0 {
        entry[0] = Some(start);
    }
    let transfer = Transfer {
        body,
        tcx,
        summaries,
    };
    // Blocks are taken in reverse postorder, so a block's predecessors along
    // forward edges are settled first and only loops revisit.
    let order = reverse_postorder(body);
    let mut rank = vec![usize::MAX; n_blocks];
    for (at, &bi) in order.iter().enumerate() {
        rank[bi] = at;
    }
    let mut work: BTreeSet<(usize, usize)> = BTreeSet::new();
    if n_blocks > 0 {
        work.insert((rank[0], 0));
    }
    while let Some((_, bi)) = work.pop_first() {
        let Some(mut state) = entry[bi].clone() else {
            continue;
        };
        let block = &body.blocks[bi];
        for (si, stmt) in block.stmts.iter().enumerate() {
            transfer.statement(&mut state, stmt, &liveness.after(bi, si));
        }
        let (out, succs) =
            transfer.terminator(state, block, &liveness.after(bi, block.stmts.len()));
        for succ in succs {
            let si = succ.0 as usize;
            if si >= n_blocks {
                continue;
            }
            let changed = match &mut entry[si] {
                Some(existing) => existing.join(&out),
                slot @ None => {
                    *slot = Some(out.clone());
                    true
                }
            };
            if changed {
                work.insert((rank[si], si));
            }
        }
    }
    UniquenessFacts {
        body,
        tcx,
        summaries,
        entry: entry
            .into_iter()
            .map(|state| state.unwrap_or_else(|| State::new(&slots)))
            .collect(),
        liveness,
        goroutine_shared,
        walked: crate::ownership::WalkedVecs::of(body),
    }
}

/// A local's own share of the lattice, before references are considered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Base {
    /// Not yet given a value on any path reaching the point.
    Uninit,
    Unique,
    Shared,
}

/// Each tracked local's index in a [`State`]: a local whose type holds no
/// handle has none, since nothing this analysis answers reads its state.
#[derive(Debug, PartialEq, Eq)]
struct Slots(Vec<u32>);

impl Slots {
    const NONE: u32 = u32::MAX;

    fn of(body: &Body, tcx: &TyCtxt) -> std::rc::Rc<Self> {
        let mut next = 0u32;
        let slots = body
            .locals
            .iter()
            .map(|decl| {
                if tracks(tcx, decl.ty) {
                    next += 1;
                    next - 1
                } else {
                    Self::NONE
                }
            })
            .collect();
        std::rc::Rc::new(Self(slots))
    }

    fn len(&self) -> usize {
        self.0.iter().filter(|&&slot| slot != Self::NONE).count()
    }

    fn of_local(&self, local: Local) -> Option<usize> {
        match self.0.get(local.0 as usize) {
            Some(&slot) if slot != Self::NONE => Some(slot as usize),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct State {
    slots: std::rc::Rc<Slots>,
    base: Vec<Base>,
    /// For each local a reference has been taken to, the reference locals.
    borrowers: BTreeMap<u32, BTreeSet<u32>>,
}

impl State {
    fn new(slots: &std::rc::Rc<Slots>) -> Self {
        Self {
            slots: std::rc::Rc::clone(slots),
            base: vec![Base::Uninit; slots.len()],
            borrowers: BTreeMap::new(),
        }
    }

    fn join(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for (mine, theirs) in self.base.iter_mut().zip(&other.base) {
            if *theirs > *mine {
                *mine = *theirs;
                changed = true;
            }
        }
        for (root, refs) in &other.borrowers {
            let mine = self.borrowers.entry(*root).or_default();
            for r in refs {
                changed |= mine.insert(*r);
            }
        }
        changed
    }

    fn base_of(&self, local: Local) -> Base {
        self.slots
            .of_local(local)
            .and_then(|slot| self.base.get(slot))
            .copied()
            .unwrap_or(Base::Shared)
    }

    fn set(&mut self, local: Local, base: Base) {
        if let Some(slot) = self
            .slots
            .of_local(local)
            .and_then(|slot| self.base.get_mut(slot))
        {
            *slot = base;
        }
    }

    fn widen(&mut self, local: Local, base: Base) {
        if let Some(slot) = self
            .slots
            .of_local(local)
            .and_then(|slot| self.base.get_mut(slot))
            && base > *slot
        {
            *slot = base;
        }
    }

    /// The locals `reference` is a reference to.
    fn roots_of(&self, reference: Local) -> Vec<Local> {
        self.borrowers
            .iter()
            .filter(|(_, refs)| refs.contains(&reference.0))
            .map(|(root, _)| Local(*root))
            .collect()
    }

    /// Marks `local` shared, and everything it is a reference to.
    fn share(&mut self, local: Local) {
        self.set(local, Base::Shared);
        for root in self.roots_of(local) {
            self.set(root, Base::Shared);
        }
    }

    fn forget_reference(&mut self, reference: Local) {
        for refs in self.borrowers.values_mut() {
            refs.remove(&reference.0);
        }
    }

    fn add_borrower(&mut self, root: Local, reference: Local) {
        if root != reference {
            self.borrowers
                .entry(root.0)
                .or_default()
                .insert(reference.0);
        }
    }
}

struct Transfer<'b> {
    body: &'b Body,
    tcx: &'b TyCtxt,
    summaries: &'b CallSummaries,
}

impl Transfer<'_> {
    fn is_reference(&self, local: Local) -> bool {
        self.body
            .locals
            .get(local.0 as usize)
            .is_some_and(|decl| matches!(self.tcx.kind_of(decl.ty), TyKind::Ref { .. }))
    }

    /// Whether the value `place` reads can carry a handle.
    fn carries_handle(&self, place: &Place) -> bool {
        place_ty(self.tcx, self.body, place).is_none_or(|ty| tracks(self.tcx, ty))
    }

    /// The state an operand hands to whatever it is written into, applying
    /// what handing it on does to its source: a live source now shares its
    /// object, and a dead one moves it.
    fn hand_on(&self, state: &mut State, op: &Operand, live_after: &LiveAfter<'_>) -> Base {
        match op {
            Operand::Const(ConstValue::Str(_)) => Base::Shared,
            Operand::Const(_) | Operand::FnRef { .. } => Base::Unique,
            Operand::Copy(place) => {
                if !self.carries_handle(place) {
                    return Base::Unique;
                }
                let root = place.local;
                let through_reference =
                    place.projection.first() == Some(&Projection::Deref) || self.is_reference(root);
                if through_reference {
                    state.share(root);
                    return Base::Shared;
                }
                if !place.projection.is_empty() {
                    state.share(root);
                    return Base::Shared;
                }
                let borrowed = state
                    .borrowers
                    .get(&root.0)
                    .is_some_and(|refs| refs.iter().any(|r| live_after.contains(Local(*r))));
                if live_after.contains(root) || borrowed {
                    state.share(root);
                    Base::Shared
                } else {
                    let moved = state.base_of(root);
                    state.set(root, Base::Shared);
                    if moved == Base::Uninit {
                        Base::Unique
                    } else {
                        moved
                    }
                }
            }
        }
    }

    /// Writes a value of state `incoming` into `place`.
    fn write(&self, state: &mut State, place: &Place, incoming: Base) {
        let root = place.local;
        if place.projection.is_empty() {
            state.set(root, incoming);
            return;
        }
        if place.projection.first() == Some(&Projection::Deref) || self.is_reference(root) {
            for target in state.roots_of(root) {
                state.widen(target, incoming);
            }
            state.widen(root, incoming);
            return;
        }
        state.widen(root, incoming);
    }

    fn statement(&self, state: &mut State, stmt: &Statement, live_after: &LiveAfter<'_>) {
        match &stmt.kind {
            StatementKind::Assign { place, rvalue } => {
                if place.projection.is_empty() && self.is_reference(place.local) {
                    state.forget_reference(place.local);
                }
                let incoming = self.rvalue(state, place, rvalue, live_after);
                self.write(state, place, incoming);
            }
            StatementKind::StaticStore {
                value: Operand::Copy(p),
                ..
            } => state.share(p.local),
            StatementKind::IterSource { dst, source, .. } => {
                if let Operand::Copy(p) = source {
                    state.share(p.local);
                }
                state.share(dst.local);
            }
            StatementKind::IterAdapter {
                dst,
                upstream,
                closure_or_arg,
                ..
            } => {
                state.share(upstream.local);
                if let Some(Operand::Copy(p)) = closure_or_arg {
                    state.share(p.local);
                }
                state.share(dst.local);
            }
            _ => {}
        }
    }

    fn rvalue(
        &self,
        state: &mut State,
        dest: &Place,
        rvalue: &Rvalue,
        live_after: &LiveAfter<'_>,
    ) -> Base {
        match rvalue {
            Rvalue::Use(op) | Rvalue::Cast { operand: op, .. } => {
                if let Operand::Copy(src) = op
                    && src.projection.is_empty()
                    && self.is_reference(src.local)
                    && dest.projection.is_empty()
                {
                    for root in state.roots_of(src.local) {
                        state.add_borrower(root, dest.local);
                    }
                }
                self.hand_on(state, op, live_after)
            }
            Rvalue::Aggregate { operands, .. } => operands
                .iter()
                .map(|op| self.hand_on(state, op, live_after))
                .max()
                .unwrap_or(Base::Unique),
            Rvalue::Repeat { value, count } => {
                let handed = self.hand_on(state, value, live_after);
                let copies_a_handle = matches!(value, Operand::Copy(p) if self.carries_handle(p));
                if *count > 1 && copies_a_handle {
                    Base::Shared
                } else {
                    handed
                }
            }
            Rvalue::Ref { place, .. } => {
                if dest.projection.is_empty() {
                    if place.projection.first() == Some(&Projection::Deref)
                        || self.is_reference(place.local)
                    {
                        for root in state.roots_of(place.local) {
                            state.add_borrower(root, dest.local);
                        }
                    }
                    state.add_borrower(place.local, dest.local);
                } else {
                    state.share(place.local);
                }
                Base::Unique
            }
            Rvalue::BinaryOp { .. } | Rvalue::UnaryOp { .. } | Rvalue::Len(_) => Base::Unique,
            Rvalue::StaticLoad(_) => Base::Shared,
            Rvalue::CallIntrinsic { name, args } => {
                if is_share_neutral_intrinsic(name) {
                    return Base::Unique;
                }
                // A carrier's payload is the handle the carrier holds, so
                // taking it out of a carrier nothing reads afterwards moves it.
                if matches!(*name, "gos_rt_result_payload" | "gos_rt_result_payload_f64")
                    && let [op @ Operand::Copy(src)] = args.as_slice()
                    && src.projection.is_empty()
                {
                    return self.hand_on(state, op, live_after);
                }
                if is_goroutine_publish(name) {
                    for op in args {
                        if let Operand::Copy(p) = op {
                            state.share(p.local);
                        }
                    }
                    return Base::Unique;
                }
                self.call_effects(
                    state,
                    args,
                    |i| runtime_arg_kept_no_handle(name, i),
                    live_after,
                );
                let scalar =
                    place_ty(self.tcx, self.body, dest).is_some_and(|ty| !tracks(self.tcx, ty));
                if runtime_answers_fresh(name) || scalar {
                    Base::Unique
                } else {
                    Base::Shared
                }
            }
        }
    }

    /// Applies a call's effect on its arguments. An argument the callee
    /// keeps is handed on; one it only reads leaves its holder's state alone
    /// but absorbs whatever the call stores into it. Answers the state of the
    /// arguments handed on, taken together.
    fn call_effects(
        &self,
        state: &mut State,
        args: &[Operand],
        kept_no_handle: impl Fn(usize) -> bool,
        live_after: &LiveAfter<'_>,
    ) -> Base {
        let mut stored = Base::Unique;
        let mut receivers: Vec<Local> = Vec::new();
        for (i, op) in args.iter().enumerate() {
            let Operand::Copy(place) = op else {
                continue;
            };
            if !self.carries_handle(place) {
                continue;
            }
            if kept_no_handle(i) {
                receivers.push(place.local);
                continue;
            }
            stored = stored.max(self.hand_on(state, op, live_after));
        }
        for receiver in receivers {
            if self.is_reference(receiver) {
                for root in state.roots_of(receiver) {
                    state.widen(root, stored);
                }
            }
            state.widen(receiver, stored);
        }
        stored
    }

    /// The state `block`'s terminator hands every successor, and those
    /// successors.
    fn terminator(
        &self,
        mut state: State,
        block: &BasicBlock,
        live_after: &LiveAfter<'_>,
    ) -> (State, Vec<BlockId>) {
        match &block.terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                target,
            } => {
                let summary = self.summaries.get(callee);
                let answer = match (summary, callee) {
                    (Some(summary), _) => {
                        let handed = self.call_effects(
                            &mut state,
                            args,
                            |i| !summary.retains.get(i).copied().unwrap_or(true),
                            live_after,
                        );
                        if summary.returns_unique {
                            Base::Unique
                        } else if summary.returns_unique_arguments {
                            handed
                        } else {
                            Base::Shared
                        }
                    }
                    (None, Operand::Const(ConstValue::Str(name))) => {
                        self.call_effects(
                            &mut state,
                            args,
                            |i| runtime_arg_kept_no_handle(name, i),
                            live_after,
                        );
                        if runtime_answers_fresh(name) {
                            Base::Unique
                        } else {
                            Base::Shared
                        }
                    }
                    (None, _) => {
                        if let Operand::Copy(p) = callee {
                            state.share(p.local);
                        }
                        self.call_effects(&mut state, args, |_| false, live_after);
                        Base::Shared
                    }
                };
                let answer = if place_ty(self.tcx, self.body, destination)
                    .is_some_and(|ty| !tracks(self.tcx, ty))
                {
                    Base::Unique
                } else {
                    answer
                };
                if destination.projection.is_empty() && self.is_reference(destination.local) {
                    state.forget_reference(destination.local);
                    for op in args {
                        let Operand::Copy(p) = op else {
                            continue;
                        };
                        if self.is_reference(p.local) {
                            for root in state.roots_of(p.local) {
                                state.add_borrower(root, destination.local);
                                state.set(root, Base::Shared);
                            }
                        } else if p.projection.is_empty() && self.carries_handle(p) {
                            // The reference answered may point into the
                            // handle's storage, as an element address does.
                            state.add_borrower(p.local, destination.local);
                        }
                    }
                }
                self.write(&mut state, destination, answer);
                (state, target.iter().copied().collect())
            }
            other => (state, successors(other)),
        }
    }
}

/// The blocks reachable from the entry, in reverse postorder.
fn reverse_postorder(body: &Body) -> Vec<usize> {
    let n = body.blocks.len();
    let succs: Vec<Vec<BlockId>> = body
        .blocks
        .iter()
        .map(|block| successors(&block.terminator))
        .collect();
    let mut seen = vec![false; n];
    let mut post = Vec::with_capacity(n);
    let mut stack: Vec<(usize, usize)> = Vec::new();
    if n > 0 {
        seen[0] = true;
        stack.push((0, 0));
    }
    while let Some(&(bi, next)) = stack.last() {
        if let Some(succ) = succs[bi].get(next) {
            if let Some(top) = stack.last_mut() {
                top.1 += 1;
            }
            let si = succ.0 as usize;
            if si < n && !seen[si] {
                seen[si] = true;
                stack.push((si, 0));
            }
        } else {
            post.push(bi);
            stack.pop();
        }
    }
    post.reverse();
    post
}

/// The blocks a panic enters: every arm of the switch on the body's unwind
/// probe but the default, which is the body proper.
fn unwind_pads(body: &Body) -> Vec<usize> {
    body.blocks
        .iter()
        .filter_map(|block| match &block.terminator {
            Terminator::SwitchInt {
                discriminant: Operand::Copy(place),
                arms,
                ..
            } if body.locals[place.local.0 as usize]
                .debug_name
                .as_ref()
                .is_some_and(|name| name.name == crate::UNWIND_PROBE_NAME) =>
            {
                Some(arms.iter().map(|(_, pad)| pad.0 as usize))
            }
            _ => None,
        })
        .flatten()
        .collect()
}

fn successors(terminator: &Terminator) -> Vec<BlockId> {
    match terminator {
        Terminator::Goto { target }
        | Terminator::Assert { target, .. }
        | Terminator::Drop { target, .. } => vec![*target],
        Terminator::SwitchInt { arms, default, .. } => {
            let mut out: Vec<BlockId> = arms.iter().map(|(_, b)| *b).collect();
            out.push(*default);
            out
        }
        Terminator::Call { target, .. } => target.iter().copied().collect(),
        _ => Vec::new(),
    }
}

/// Whether a local of `ty` can hold a handle this analysis tracks.
fn tracks(tcx: &TyCtxt, ty: Ty) -> bool {
    !matches!(
        tcx.kind_of(ty),
        TyKind::Bool
            | TyKind::Char
            | TyKind::Int(_)
            | TyKind::Float(_)
            | TyKind::Unit
            | TyKind::Never
            | TyKind::Duration
            | TyKind::Instant
            | TyKind::Simd { .. }
            | TyKind::FnDef { .. }
            | TyKind::FnPtr(_)
    )
}

/// The type of the value `place` names, or `None` when a step is not
/// statically resolvable here.
pub(crate) fn place_ty(tcx: &TyCtxt, body: &Body, place: &Place) -> Option<Ty> {
    let mut ty = body.locals.get(place.local.0 as usize)?.ty;
    for step in &place.projection {
        let mut base = ty;
        if !matches!(step, Projection::Deref) {
            while let TyKind::Ref { inner, .. } = tcx.kind_of(base) {
                base = *inner;
            }
        }
        ty = match (step, tcx.kind_of(base)) {
            (Projection::Deref, TyKind::Ref { inner, .. }) => *inner,
            (Projection::Field(i), TyKind::Adt { def, substs }) => {
                *tcx.adt_field_tys(*def, substs)?.get(*i as usize)?
            }
            (Projection::Field(i), TyKind::Tuple(elems)) => *elems.get(*i as usize)?,
            (
                Projection::Index(_),
                TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. },
            ) => *elem,
            _ => return None,
        };
    }
    Some(ty)
}

fn place_mentions(place: &Place, local: Local) -> bool {
    place.local == local
        || place
            .projection
            .iter()
            .any(|step| matches!(step, Projection::Index(i) if *i == local))
}

/// The RC bookkeeping intrinsics: they account for a holder made by some
/// other statement, or end one, and make or end no observer themselves.
pub(crate) fn is_share_neutral_intrinsic(name: &str) -> bool {
    is_release_intrinsic(name)
        || matches!(
            name,
            "gos_rt_rc_retain"
                | "gos_rt_vec_retain"
                | "gos_rt_str_retain_typed"
                | "gos_rt_str_retain"
                | "gos_rt_map_retain"
                | "gos_rt_aggr_retain_children"
                | "gos_rt_option_slot_retain"
                | "gos_rt_option_slot_retain_ok"
                | "gos_rt_option_slot_retain_err"
                | "gos_rt_result_payload_retain"
        )
}

/// The intrinsics that give back a share of their argument and read nothing
/// else. Each null-checks what it is handed.
pub(crate) fn is_release_intrinsic(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_rc_release"
            | "gos_rt_vec_free"
            | "gos_rt_vec_free_unless_returned"
            | "gos_rt_str_free"
            | "gos_rt_str_free_typed"
            | "gos_rt_map_free"
            | "gos_rt_set_free"
            | "gos_rt_deque_free"
            | "gos_rt_map_field_release"
            | "gos_rt_set_field_release"
            | "gos_rt_deque_field_release"
            | "gos_rt_bheap_field_release"
            | "gos_rt_json_field_release"
            | "gos_rt_aggr_release_children"
            | "gos_rt_option_slot_release"
            | "gos_rt_option_slot_release_ok"
            | "gos_rt_option_slot_release_err"
            | "gos_rt_result_payload_release"
            | "gos_rt_result_ok_payload_release"
    )
}

/// The intrinsics that publish their argument to other goroutines.
fn is_goroutine_publish(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_rc_mark_shared"
            | "gos_rt_aggr_mark_shared_children"
            | "gos_rt_rc_pin"
            | "gos_rt_aggr_pin_children"
            | "gos_rt_vec_mark_shared"
            | "gos_rt_map_mark_shared"
            | "gos_rt_set_mark_shared"
    )
}

/// The runtime helpers whose answer is a value no argument or global holds.
pub(crate) fn runtime_answers_fresh(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_vec_with_capacity"
            | "Vec::new"
            | "Vec::with_capacity"
            | "gos_rt_vec_new"
            | "gos_rt_vec_new_typed"
            | "gos_rt_vec_with_capacity_typed"
            | "gos_rt_vec_from_arr"
            | "gos_rt_vec_from_packed_arr"
            | "gos_rt_vec_repeat_primitive"
            | "gos_rt_vec_clone"
            | "gos_rt_vec_clone_field"
            | "gos_rt_map_clone"
            | "gos_rt_set_clone"
            | "gos_rt_deque_clone"
            | "gos_rt_queue_clone"
            | "gos_rt_stack_clone"
            | "gos_rt_par_run"
            // A map's `remove` hands over the value it held, which nothing
            // else reaches once it leaves the table.
            | "gos_rt_map_pop_i64"
            | "gos_rt_map_pop_str"
            | "gos_rt_map_pop_typed_str"
            | "gos_rt_map_pop_skey"
            | "gos_rt_map_pop_ekey"
    ) || answers_fresh_table(name)
        || gossamer_abi::lookup(name).is_some_and(|entry| {
            // A sequence combinator builds the collection it answers, so nothing
            // else holds it.
            entry.mints_string()
                || (entry.combinator.is_some() && entry.sig.ret == gossamer_abi::AbiType::Ptr)
        })
}

/// Whether `name` builds a `Map`, `Set`, or deque nothing else holds.
fn answers_fresh_table(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_map_new"
            | "gos_rt_map_new_with_capacity"
            | "gos_rt_map_new_with_capacity_typed"
            | "Map::new"
            | "collections::Map::new"
            | "HashMap::new"
            | "collections::HashMap::new"
            | "Map::with_capacity"
            | "collections::Map::with_capacity"
            | "BTreeMap::new"
            | "collections::BTreeMap::new"
            | "gos_rt_set_new"
            | "gos_rt_btree_set_new"
            | "Set::new"
            | "collections::Set::new"
            | "BTreeSet::new"
            | "collections::BTreeSet::new"
            | "gos_rt_deque_new"
            | "gos_rt_deque_new_typed"
            | "gos_rt_queue_new"
            | "gos_rt_stack_new"
            | "Deque::new"
            | "collections::Deque::new"
            | "Queue::new"
            | "collections::Queue::new"
            | "Stack::new"
            | "collections::Stack::new"
    )
}

/// Whether the table method `name` reads or changes its receiver in place and
/// keeps no handle to it: an insert stores its key and value, not the table,
/// and a lookup answers a stored value, not the table. `gos_rt_deque_vec`
/// answers the deque's own storage, which only tags its element layout right
/// after construction.
fn table_receiver_only(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "gos_rt_map_insert",
        "gos_rt_map_get",
        "gos_rt_map_len",
        "gos_rt_map_contains",
        "gos_rt_map_remove",
        "gos_rt_map_inc",
        "gos_rt_map_is_empty",
        "gos_rt_set_insert",
        "gos_rt_set_contains",
        "gos_rt_set_remove",
        "gos_rt_set_len",
        "gos_rt_set_is_empty",
        "gos_rt_deque_push",
        "gos_rt_deque_len",
        "gos_rt_deque_is_empty",
    ];
    name == "gos_rt_deque_vec" || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// Whether the runtime helper `name` neither keeps nor hands out a handle to
/// its argument at `index`: it reads or changes what the argument reaches in
/// place and answers nothing that aliases it.
pub(crate) fn runtime_arg_kept_no_handle(name: &str, index: usize) -> bool {
    let receiver_only = matches!(
        name,
        // An arm query reads a carrier's tag and nothing it holds.
        "gos_rt_result_disc"
            | "gos_rt_result_is_ok"
            | "gos_rt_result_is_err"
            | "gos_rt_option_is_some"
            | "gos_rt_option_is_none"
        // Tagging a vector's element kind writes its header and keeps nothing.
            | "gos_rt_vec_mark_rc_elems"
            | "gos_rt_vec_mark_str_elems"
            | "gos_rt_vec_mark_json_elems"
            | "gos_rt_vec_mark_map_elems"
            | "gos_rt_vec_mark_vec_elems"
            | "gos_rt_vec_mark_weak_elems"
            | "gos_rt_vec_set_elem_meta"
            | "gos_rt_vec_set_slot_children"
            | "gos_rt_vec_share_elements"
            | "gos_rt_vec_len"
            | "gos_rt_len"
            | "gos_rt_len_is_zero"
            | "gos_rt_vec_capacity"
            | "gos_rt_vec_is_empty"
            | "gos_rt_vec_push"
            | "gos_rt_vec_push_i64"
            | "gos_rt_vec_push_take"
            | "gos_rt_vec_pop"
            | "gos_rt_vec_reserve"
            | "gos_rt_vec_reserve_at_least"
            | "gos_rt_vec_get_i64"
            | "gos_rt_vec_get_i64_unchecked"
            | "gos_rt_vec_get_f64"
            | "gos_rt_vec_set_i64"
            | "gos_rt_vec_set_i64_unchecked"
            | "gos_rt_vec_swap_safe"
            | "gos_rt_vec_swap_unchecked"
            | "gos_rt_vec_clone"
            | "gos_rt_vec_clone_field"
            | "gos_rt_map_clone"
            | "gos_rt_set_clone"
            | "gos_rt_deque_clone"
            | "gos_rt_queue_clone"
            | "gos_rt_stack_clone"
            | "gos_rt_str_len"
            | "gos_rt_str_byte_len"
            | "gos_rt_str_char_at"
            | "gos_rt_str_byte_at"
            | "gos_rt_str_is_empty"
            | "gos_rt_map_get_or_i64_i64"
            | "gos_rt_map_get_or_str_i64"
            | "gos_rt_map_get_or_typed_str_i64"
            | "gos_rt_map_inc_at_str_i64"
            | "gos_rt_map_inc_fields_str_i64"
            | "gos_rt_map_inc_substring_str_i64"
            | "gos_rt_map_get_or_substring_str_str"
            | "gos_rt_map_get_or_substring_str_i64"
            | "gos_rt_map_get_opt_substring_str"
            | "gos_rt_map_contains_substring_str"
            | "gos_rt_map_or_insert_substring_str_i64"
            | "gos_rt_map_inc_i64"
            | "gos_rt_map_inc_str_i64"
            | "gos_rt_map_inc_typed_str_i64"
            | "gos_rt_map_or_insert_i64_i64"
            | "gos_rt_map_or_insert_str_i64"
            | "gos_rt_map_or_insert_typed_str_i64"
            | "gos_rt_map_or_insert_i64_str"
            | "gos_rt_map_or_insert_typed_str_str"
    );
    (index == 0 && (receiver_only || table_receiver_only(name)))
        || (index == 1
            && matches!(
                name,
                "gos_rt_map_get_or_str_i64"
                    | "gos_rt_map_get_or_typed_str_i64"
                    | "gos_rt_map_inc_str_i64"
                    | "gos_rt_map_inc_typed_str_i64"
                    | "gos_rt_map_inc_at_str_i64"
                    | "gos_rt_map_inc_fields_str_i64"
                    | "gos_rt_map_inc_substring_str_i64"
                    | "gos_rt_map_get_or_substring_str_str"
                    | "gos_rt_map_get_or_substring_str_i64"
                    | "gos_rt_map_get_opt_substring_str"
                    | "gos_rt_map_contains_substring_str"
                    | "gos_rt_map_or_insert_substring_str_i64"
                    | "gos_rt_map_or_insert_str_i64"
                    | "gos_rt_map_or_insert_typed_str_i64"
                    | "gos_rt_map_or_insert_typed_str_str"
            ))
}

/// A set of locals.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalSet(Vec<u64>);

impl LocalSet {
    fn new(n: usize) -> Self {
        Self(vec![0; n.div_ceil(64)])
    }

    fn contains(&self, local: Local) -> bool {
        let i = local.0 as usize;
        self.0.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0)
    }

    fn insert(&mut self, local: Local) {
        let i = local.0 as usize;
        if let Some(w) = self.0.get_mut(i / 64) {
            *w |= 1 << (i % 64);
        }
    }

    fn remove(&mut self, local: Local) {
        let i = local.0 as usize;
        if let Some(w) = self.0.get_mut(i / 64) {
            *w &= !(1 << (i % 64));
        }
    }

    fn subtract(&mut self, other: &Self) {
        for (word, gone) in self.0.iter_mut().zip(&other.0) {
            *word &= !gone;
        }
    }

    fn union(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for (mine, theirs) in self.0.iter_mut().zip(&other.0) {
            let next = *mine | theirs;
            changed |= next != *mine;
            *mine = next;
        }
        changed
    }
}

/// Which locals are read later, counting a local's own releases as no read.
pub(crate) struct Liveness {
    live_in: Vec<LocalSet>,
    live_out: Vec<LocalSet>,
    /// Per block, each local the block mentions with the positions that
    /// decide its liveness, in order: `(position, read)`, where `read` says
    /// the statement (or, at the statement count, the terminator) reads the
    /// local and otherwise gives it a whole new value.
    events: Vec<HashMap<u32, Vec<(u32, bool)>>>,
}

/// Whether locals are live just after one statement of a block.
struct LiveAfter<'a> {
    liveness: &'a Liveness,
    block: usize,
    stmt: usize,
}

impl LiveAfter<'_> {
    fn contains(&self, local: Local) -> bool {
        self.liveness.live_after(self.block, self.stmt, local)
    }
}

/// What a statement does to liveness, read backward: the locals it gives a
/// whole new value, then the locals it reads.
#[derive(Default)]
struct LiveEffect {
    kills: Vec<Local>,
    gens: Vec<Local>,
}

/// Where a liveness transfer writes its effect.
trait LiveSink {
    fn gen_local(&mut self, local: Local);
    fn kill_local(&mut self, local: Local);
}

impl LiveSink for LiveEffect {
    fn gen_local(&mut self, local: Local) {
        self.gens.push(local);
    }

    fn kill_local(&mut self, local: Local) {
        self.kills.push(local);
    }
}

impl Liveness {
    /// Whether `local` is read on some path from the start of `block`. A
    /// release is no read.
    pub(crate) fn read_on_entry(&self, block: BlockId, local: Local) -> bool {
        self.live_in[block.0 as usize].contains(local)
    }

    pub(crate) fn compute(body: &Body, tcx: &TyCtxt) -> Self {
        let n_locals = body.locals.len();
        let mut inline = LocalSet::new(n_locals);
        for (i, decl) in body.locals.iter().enumerate() {
            let value = matches!(
                tcx.kind_of(decl.ty),
                TyKind::Tuple(_) | TyKind::Array { .. } | TyKind::Adt { .. }
            ) && !tcx.is_rc_managed(decl.ty);
            if value {
                inline.insert(Local(u32::try_from(i).unwrap_or(u32::MAX)));
            }
        }
        let n_blocks = body.blocks.len();
        // Each block's effect, read backward, is `gen ∪ (live - kill)`; the
        // fixpoint below applies it whole instead of statement by statement.
        let mut gens = vec![LocalSet::new(n_locals); n_blocks];
        let mut kills = vec![LocalSet::new(n_locals); n_blocks];
        let mut events: Vec<HashMap<u32, Vec<(u32, bool)>>> = Vec::with_capacity(n_blocks);
        for (bi, block) in body.blocks.iter().enumerate() {
            let mut effects: Vec<LiveEffect> = block
                .stmts
                .iter()
                .map(|stmt| {
                    let mut effect = LiveEffect::default();
                    statement_liveness(stmt, &inline, &mut effect);
                    effect
                })
                .collect();
            let mut last = LiveEffect::default();
            terminator_liveness(&block.terminator, &mut last);
            effects.push(last);
            let mut block_events: HashMap<u32, Vec<(u32, bool)>> = HashMap::new();
            for (at, effect) in effects.iter().enumerate() {
                let at = u32::try_from(at).unwrap_or(u32::MAX);
                for local in &effect.kills {
                    if !effect.gens.contains(local) {
                        block_events.entry(local.0).or_default().push((at, false));
                    }
                }
                for local in &effect.gens {
                    let positions = block_events.entry(local.0).or_default();
                    if positions.last() != Some(&(at, true)) {
                        positions.push((at, true));
                    }
                }
            }
            for effect in effects.iter().rev() {
                for local in &effect.kills {
                    gens[bi].remove(*local);
                    kills[bi].insert(*local);
                }
                for local in &effect.gens {
                    gens[bi].insert(*local);
                }
            }
            events.push(block_events);
        }
        let mut live_in = vec![LocalSet::new(n_locals); n_blocks];
        let mut live_out = vec![LocalSet::new(n_locals); n_blocks];
        let mut preds = predecessors(body);
        // A panic in any call enters the pads that run the pending `defer`s,
        // so what they read is live throughout the body.
        let pads = unwind_pads(body);
        for &pad in &pads {
            preds[pad] = (0..n_blocks).collect();
        }
        let mut work: Vec<usize> = (0..n_blocks).collect();
        let mut queued = vec![true; n_blocks];
        while let Some(bi) = work.pop() {
            queued[bi] = false;
            let mut out = LocalSet::new(n_locals);
            for succ in successors(&body.blocks[bi].terminator) {
                if let Some(set) = live_in.get(succ.0 as usize) {
                    out.union(set);
                }
            }
            for &pad in &pads {
                out.union(&live_in[pad]);
            }
            let mut live = out.clone();
            live.subtract(&kills[bi]);
            live.union(&gens[bi]);
            live_out[bi] = out;
            if live != live_in[bi] {
                live_in[bi] = live;
                for &p in &preds[bi] {
                    if !queued[p] {
                        queued[p] = true;
                        work.push(p);
                    }
                }
            }
        }
        Self {
            live_in,
            live_out,
            events,
        }
    }

    /// The liveness just after statement `stmt` of block `block` (the
    /// terminator at the statement count).
    fn after(&self, block: usize, stmt: usize) -> LiveAfter<'_> {
        LiveAfter {
            liveness: self,
            block,
            stmt,
        }
    }

    /// The first position at or past `from` that decides `local`, or the
    /// block's exit.
    fn decided_from(&self, block: usize, from: usize, local: Local) -> bool {
        let from = u32::try_from(from).unwrap_or(u32::MAX);
        if let Some(list) = self.events.get(block).and_then(|e| e.get(&local.0)) {
            let at = list.partition_point(|&(position, _)| position < from);
            if let Some(&(_, read)) = list.get(at) {
                return read;
            }
        }
        self.live_out
            .get(block)
            .is_some_and(|set| set.contains(local))
    }

    fn live_after(&self, block: usize, stmt: usize, local: Local) -> bool {
        self.decided_from(block, stmt.saturating_add(1), local)
    }

    fn live_before(&self, block: usize, stmt: usize, local: Local) -> bool {
        self.decided_from(block, stmt, local)
    }
}

fn predecessors(body: &Body) -> Vec<Vec<usize>> {
    let mut preds = vec![Vec::new(); body.blocks.len()];
    for (bi, block) in body.blocks.iter().enumerate() {
        for succ in successors(&block.terminator) {
            if let Some(list) = preds.get_mut(succ.0 as usize) {
                list.push(bi);
            }
        }
    }
    preds
}

fn gen_place(place: &Place, live: &mut impl LiveSink) {
    live.gen_local(place.local);
    for step in &place.projection {
        if let Projection::Index(i) = step {
            live.gen_local(*i);
        }
    }
}

fn gen_operand(op: &Operand, live: &mut impl LiveSink) {
    if let Operand::Copy(place) = op {
        gen_place(place, live);
    }
}

/// The local a retain or a release names, when every argument is rooted at
/// it. Adjusting a count observes nothing, so neither is a read.
fn count_adjusted_local(rvalue: &Rvalue) -> Option<Local> {
    let Rvalue::CallIntrinsic { name, args } = rvalue else {
        return None;
    };
    if !is_share_neutral_intrinsic(name) {
        return None;
    }
    // `gos_rt_vec_free_unless_returned` releases its first argument's share
    // when it is not the frame's returned value; the second only names the
    // value the frame keeps.
    if *name == "gos_rt_vec_free_unless_returned" {
        return match args.first() {
            Some(Operand::Copy(p))
                if p.projection
                    .iter()
                    .all(|s| matches!(s, Projection::Field(_))) =>
            {
                Some(p.local)
            }
            _ => None,
        };
    }
    let mut root = None;
    for op in args {
        match op {
            Operand::Copy(p) => {
                if p.projection
                    .iter()
                    .any(|s| !matches!(s, Projection::Field(_)))
                {
                    return None;
                }
                match root {
                    None => root = Some(p.local),
                    Some(r) if r == p.local => {}
                    Some(_) => return None,
                }
            }
            Operand::Const(_) => {}
            Operand::FnRef { .. } => return None,
        }
    }
    root
}

fn statement_liveness(stmt: &Statement, inline: &LocalSet, live: &mut impl LiveSink) {
    match &stmt.kind {
        StatementKind::Assign { place, rvalue } => {
            if place.projection.is_empty() {
                live.kill_local(place.local);
            } else if !(inline.contains(place.local)
                && place
                    .projection
                    .iter()
                    .all(|step| matches!(step, Projection::Field(_))))
            {
                // A write through a handle or a reference reads that handle.
                // A field of a value held in place is written without reading
                // the value, and the write does not end the rest of it either.
                gen_place(place, live);
            }
            if count_adjusted_local(rvalue).is_some() {
                return;
            }
            rvalue_liveness(rvalue, live);
        }
        StatementKind::StaticStore { value, .. } => gen_operand(value, live),
        StatementKind::SetDiscriminant { place, .. } => gen_place(place, live),
        StatementKind::IterSource { dst, source, .. } => {
            gen_place(dst, live);
            gen_operand(source, live);
        }
        StatementKind::IterAdapter {
            dst,
            upstream,
            closure_or_arg,
            ..
        } => {
            gen_place(dst, live);
            gen_place(upstream, live);
            if let Some(op) = closure_or_arg {
                gen_operand(op, live);
            }
        }
        _ => {}
    }
}

fn rvalue_liveness(rvalue: &Rvalue, live: &mut impl LiveSink) {
    match rvalue {
        Rvalue::Use(op)
        | Rvalue::Cast { operand: op, .. }
        | Rvalue::UnaryOp { operand: op, .. } => {
            gen_operand(op, live);
        }
        Rvalue::Repeat { value, .. } => gen_operand(value, live),
        Rvalue::BinaryOp { lhs, rhs, .. } => {
            gen_operand(lhs, live);
            gen_operand(rhs, live);
        }
        Rvalue::Aggregate { operands: ops, .. } | Rvalue::CallIntrinsic { args: ops, .. } => {
            for op in ops {
                gen_operand(op, live);
            }
        }
        Rvalue::Len(place) | Rvalue::Ref { place, .. } => gen_place(place, live),
        Rvalue::StaticLoad(_) => {}
    }
}

fn terminator_liveness(terminator: &Terminator, live: &mut impl LiveSink) {
    match terminator {
        Terminator::Call {
            callee,
            args,
            destination,
            ..
        } => {
            if destination.projection.is_empty() {
                live.kill_local(destination.local);
            } else {
                gen_place(destination, live);
            }
            gen_operand(callee, live);
            for op in args {
                gen_operand(op, live);
            }
        }
        Terminator::SwitchInt { discriminant, .. } => gen_operand(discriminant, live),
        Terminator::Assert { cond, .. } => gen_operand(cond, live),
        Terminator::Drop { place, .. } => gen_place(place, live),
        Terminator::Return => live.gen_local(Local::RETURN),
        _ => {}
    }
}
