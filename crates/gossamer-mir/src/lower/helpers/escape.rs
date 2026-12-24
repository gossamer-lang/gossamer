//! Conservative escape analysis driving automatic arena regions.
//!
//! A loop body whose allocations provably do not outlive the iteration can
//! be wrapped in an arena region (`gos_rt_arena_push` .. `arena_pop`) so
//! the whole iteration's heap is reclaimed in one bulk free instead of a
//! per-node reference-count teardown. This is what lets idiomatic
//! allocation-churn code (build a tree, consume it, discard) approach a
//! tracing GC's throughput without the user writing a single annotation.
//!
//! Soundness is the entire game: regioning a loop whose allocations DO
//! escape is a use-after-free. Every check here is a conservative
//! over-approximation - when in doubt, the loop is NOT regioned.

use std::collections::{HashMap, HashSet};

use gossamer_hir::{
    HirBlock, HirExpr, HirExprKind, HirFn, HirId, HirItemKind, HirPat, HirProgram, HirStmt,
    HirStmtKind,
};
use gossamer_resolve::DefId;
use gossamer_types::{FnSig, ParamIdx, Ty, TyCtxt, TyKind};

use super::effects::{
    ProgramEffects, STATELESS_STD_MODULES, StdCall, is_automatic_method, is_builtin_data, std_call,
    strands_heap_child,
};
use super::fn_values::{FnKey, FnValues, called_signature};
use super::for_loop::detect_for_loop;
use gossamer_types::is_mutating_method_name;

/// Whether a call never returns: typed `!`, or one of the builtins that end
/// the goroutine (`panic`, `todo`, `unimplemented`, `unreachable`).
fn diverges(tcx: &TyCtxt, call: &HirExpr, callee: &HirExpr) -> bool {
    matches!(tcx.kind_of(call.ty), TyKind::Never)
        || matches!(&callee.kind, HirExprKind::Path { def: None, segments }
        if matches!(
            segments.as_slice(),
            [name] if matches!(name.name.as_str(), "panic" | "todo" | "unimplemented" | "unreachable")
        ))
}

/// True for types whose values carry no heap ownership - copying or
/// dropping them frees nothing, so they can flow out of a region freely.
pub(crate) fn is_copy_ty(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(
        tcx.kind_of(ty),
        TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Unit
    )
}

/// Every identifier a pattern binds, walking tuple / variant / struct / ref /
/// `@` sub-patterns so a destructured `let a, b = …` registers both names.
pub(crate) fn pat_binding_names(pat: &gossamer_hir::HirPat, out: &mut Vec<String>) {
    use gossamer_hir::HirPatKind;
    match &pat.kind {
        HirPatKind::Binding { name, .. } => out.push(name.name.clone()),
        HirPatKind::At { name, sub, .. } => {
            out.push(name.name.clone());
            pat_binding_names(sub, out);
        }
        HirPatKind::Tuple(parts) | HirPatKind::Variant { fields: parts, .. } => {
            for p in parts {
                pat_binding_names(p, out);
            }
        }
        HirPatKind::Slice {
            prefix,
            rest,
            suffix,
        } => {
            for p in prefix {
                pat_binding_names(p, out);
            }
            if let Some(rest) = rest {
                pat_binding_names(rest, out);
            }
            for p in suffix {
                pat_binding_names(p, out);
            }
        }
        HirPatKind::Struct { fields, .. } => {
            for f in fields {
                match &f.pattern {
                    Some(p) => pat_binding_names(p, out),
                    // Shorthand `Foo { x }` binds the field name itself.
                    None => out.push(f.name.name.clone()),
                }
            }
        }
        HirPatKind::Ref { inner, .. } => pat_binding_names(inner, out),
        HirPatKind::Or(alts) => {
            // Every arm of an or-pattern binds the same names; one arm suffices.
            if let Some(first) = alts.first() {
                pat_binding_names(first, out);
            }
        }
        HirPatKind::Wildcard
        | HirPatKind::Literal(_)
        | HirPatKind::Rest
        | HirPatKind::Range { .. } => {}
    }
}

/// Root path name of a place expression (`x`, `*x`, `x.f`, `x[i]`, `&x`).
fn place_root_name(expr: &HirExpr) -> Option<&str> {
    match &expr.kind {
        HirExprKind::Path { segments, .. } => segments.first().map(|s| s.name.as_str()),
        HirExprKind::Unary { operand, .. } => place_root_name(operand),
        HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            place_root_name(receiver)
        }
        HirExprKind::Index { base, .. } => place_root_name(base),
        _ => None,
    }
}

/// Why a loop body that allocates was not auto-regioned. Surfaced through
/// `GOS_ARENA_TRACE` so the otherwise-silent slow path (the value lives on
/// the per-node RC teardown instead of an O(1) bulk free) becomes
/// debuggable, and the user knows where a manual `arena { }` would pay off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegionReject {
    EarlyExitOrCapture,
    NestedLoop,
    MethodCall,
    EscapingArg,
    OuterShare,
    HeapAssign,
    UnsafeCallee,
    UnresolvedCallee,
    DeferGoOrItem,
    StrandedChild,
    StaticRead,
    GarbageCallee,
}

impl RegionReject {
    /// One-line, user-facing explanation of the rejection.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::EarlyExitOrCapture => {
                "body leaves the loop with a heap value, or has a closure or select (would carry a region value out)"
            }
            Self::NestedLoop => {
                "body contains a nested loop that allocates without a region of its own"
            }
            Self::MethodCall => {
                "body mutates a value from outside the loop through a method, or calls a method nothing vets"
            }
            Self::EscapingArg => {
                "body hands a value from outside the loop to a call that may keep it or write into it"
            }
            Self::OuterShare => "body takes a share of a value from outside the loop out of a call",
            Self::HeapAssign => {
                "body assigns a heap value into a binding that outlives the iteration"
            }
            Self::UnsafeCallee => {
                "body calls a function that may let a value escape (a goroutine, channel, static, or closure)"
            }
            Self::UnresolvedCallee => "body calls through an unresolved/indirect callee",
            Self::DeferGoOrItem => "body contains a defer, go, or nested item",
            Self::StaticRead => {
                "body reads a static holding heap storage, whose copy lives outside region storage"
            }
            Self::GarbageCallee => {
                "body calls a function that runs a loop allocating on every turn without a region of its own, whose temporaries would pile up in this region"
            }
            Self::StrandedChild => {
                "body builds a value that keeps a runtime handle (a set, deque, channel, lock, or file) inside region storage, which the bulk free would never release"
            }
        }
    }
}

/// The auto-region decision for a loop body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RegionDecision {
    /// Eligible: the body allocates and provably nothing escapes.
    Region,
    /// The body allocates a heap value each iteration but was rejected - the
    /// per-iteration heap is torn down node-by-node instead of bulk-freed.
    /// The detail names the construct that decided it, when there is one.
    Reject(RegionReject, Option<String>),
    /// The body allocates nothing, so a region would be pure overhead.
    NoAlloc,
}

/// Where a value inside a region body may have its storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// A `Copy` value, or one built during this iteration from nothing that
    /// outlives it: region storage that holds no share of an outer value.
    Fresh,
    /// May be, or share, storage that existed before the iteration began.
    Outer,
}

impl Origin {
    fn join(self, other: Self) -> Self {
        if self == Self::Outer || other == Self::Outer {
            Self::Outer
        } else {
            Self::Fresh
        }
    }
}

/// Walks a loop body and decides whether it is safe to wrap in an arena
/// region.
///
/// A region is bulk-freed at its pop without a per-object teardown, so two
/// things must hold. No region value may be reachable once the iteration
/// ends: nothing built here is stored into, returned to, or broken out to
/// storage that outlives it. And no region object may hold a share of an
/// outer value: the bulk free never gives that share back. Every binding the
/// body introduces is therefore classified by [`Origin`], and a value from
/// outside may be read, bound, or handed to a callee whose summary leaves it
/// untouched, but never placed inside anything the region builds.
pub(crate) struct LoopEligibility<'a> {
    tcx: &'a TyCtxt,
    effects: &'a ProgramEffects,
    /// Bindings introduced inside the body. A name absent here is from
    /// outside the body.
    locals: HashMap<String, Origin>,
    /// Labels of the loops nested inside the body, innermost last. A `break`
    /// or `continue` that targets one of them stays inside the body.
    inner_loops: Vec<Option<String>>,
    /// Whether an exit that leaves the body is admitted. Lowering pops a
    /// loop's region on every edge out of its body; a lexical block or a
    /// closure body pops only at its fall-through.
    exits_allowed: bool,
    ok: bool,
    /// True once the body is seen to allocate a heap value (a call returning a
    /// heap type, etc.). A region only pays off if there is something to arena;
    /// a purely-scalar body (a counter scan, byte stores) must NOT be wrapped,
    /// or every iteration pays two `arena_push`/`arena_pop` calls for nothing.
    allocates: bool,
    /// First rejection reason and the construct behind it, for the
    /// `GOS_ARENA_TRACE` diagnostic. Only meaningful once `ok` is false.
    reject: Option<(RegionReject, Option<String>)>,
}

impl<'a> LoopEligibility<'a> {
    pub fn new(tcx: &'a TyCtxt, effects: &'a ProgramEffects) -> Self {
        Self {
            tcx,
            effects,
            locals: HashMap::new(),
            inner_loops: Vec::new(),
            exits_allowed: false,
            ok: true,
            allocates: false,
            reject: None,
        }
    }

    /// Marks the body ineligible and records the first rejection reason.
    fn reject(&mut self, r: RegionReject) {
        self.reject_at(r, None);
    }

    fn reject_at(&mut self, r: RegionReject, detail: Option<String>) {
        self.ok = false;
        if self.reject.is_none() {
            self.reject = Some((r, detail));
        }
    }

    /// A call/expression result type that lives on the heap (so wrapping the
    /// body in an arena region can bulk-free it). Scalars / unit / refs do not.
    ///
    /// A tuple lives on the heap only if it carries a heap element: a tuple of
    /// scalars (e.g. an `lcg(s) -> (i64, i64)` result) is returned in registers
    /// / an sret slot on the compiled tiers and never allocates, so wrapping
    /// its loop in a region frees nothing and only pays two `arena_push`/
    /// `arena_pop` calls per iteration - exactly the "purely-scalar body must
    /// not be wrapped" case this analysis exists to avoid.
    ///
    /// An `Option` or `Result` is carried inline as two words, so it lives on
    /// the heap only through its payload: a heap payload, or one that is
    /// itself two words wide and so boxed (`Option<Option<T>>`, `Option<i128>`).
    ///
    /// A struct the program declares without `impl Drop` is laid out in slots
    /// the way a tuple is, so it too lives on the heap only through a field.
    fn is_alloc_ty(&self, ty: Ty) -> bool {
        self.is_alloc_ty_within(ty, &mut Vec::new())
    }

    /// [`Self::is_alloc_ty`], with `open` the structs whose fields are being
    /// read: one reached again through its own fields counts as allocating.
    fn is_alloc_ty_within(&self, ty: Ty, open: &mut Vec<gossamer_resolve::DefId>) -> bool {
        match self.tcx.kind_of(ty) {
            TyKind::Adt { substs, .. } if self.tcx.is_carrier(ty) => {
                substs.types().into_iter().any(|payload| {
                    self.is_alloc_ty_within(payload, open)
                        || self.tcx.is_two_word_value(payload)
                        || self.tcx.is_wide_int(payload)
                })
            }
            TyKind::Adt { def, substs }
                if substs.types().is_empty()
                    && self.tcx.is_program_adt(ty)
                    && !self.tcx.is_drop_type(*def)
                    && !self.tcx.is_rc_managed(ty)
                    && self.tcx.struct_field_tys(*def).is_some() =>
            {
                if open.contains(def) {
                    return true;
                }
                open.push(*def);
                let fields = self.tcx.struct_field_tys(*def).map(<[Ty]>::to_vec);
                let allocates = fields
                    .unwrap_or_default()
                    .into_iter()
                    .any(|field| self.is_alloc_ty_within(field, open));
                open.pop();
                allocates
            }
            TyKind::Adt { .. }
            | TyKind::Vec(_)
            | TyKind::Slice(_)
            | TyKind::HashMap { .. }
            | TyKind::String
            | TyKind::DynError
            | TyKind::JsonValue => true,
            TyKind::Tuple(elems) => elems.iter().any(|t| self.is_alloc_ty_within(*t, open)),
            _ => false,
        }
    }

    fn verdict(&self) -> RegionDecision {
        match (self.ok, self.allocates) {
            (true, true) => RegionDecision::Region,
            (_, false) => RegionDecision::NoAlloc,
            (false, true) => {
                let (reason, detail) = self
                    .reject
                    .clone()
                    .unwrap_or((RegionReject::EarlyExitOrCapture, None));
                RegionDecision::Reject(reason, detail)
            }
        }
    }

    /// Decides whether `body` (a loop body expression) is region-eligible,
    /// reporting *why* an allocating body was rejected so `GOS_ARENA_TRACE`
    /// can explain the perf cliff. `Region` iff the body allocates and
    /// provably nothing escapes.
    pub fn decide(mut self, body: &HirExpr) -> RegionDecision {
        // The walk visits the whole body (it does not stop at the first
        // rejection), so `allocates` is accurate even when `ok` is already
        // false - letting us tell a real perf cliff (allocates + rejected)
        // from an irrelevant scalar loop. `ok` is monotone, so visiting extra
        // nodes after a rejection cannot change the eligibility verdict.
        self.exits_allowed = true;
        self.expr(body);
        self.verdict()
    }

    /// Decides whether a nested lexical block can own one automatic region.
    /// Unlike a loop body, its tail is observed by the enclosing expression,
    /// so a non-Copy tail would let a region pointer escape through the block
    /// result. Function bodies deliberately do not use this entry point: a
    /// returned value has the same escape hazard.
    pub fn decide_lexical_block(mut self, block: &HirBlock) -> RegionDecision {
        self.block(block);
        if block
            .tail
            .as_ref()
            .is_some_and(|tail| !is_copy_ty(self.tcx, tail.ty))
        {
            self.reject(RegionReject::EarlyExitOrCapture);
        }
        self.verdict()
    }

    fn block(&mut self, b: &HirBlock) -> Origin {
        let saved = self.locals.clone();
        for s in &b.stmts {
            match &s.kind {
                HirStmtKind::Let { pattern, init, .. } => {
                    let origin = init.as_ref().map_or(Origin::Fresh, |e| self.expr(e));
                    // A lifted closure's prologue binds each captured value
                    // through an env load. The binding names a value the
                    // enclosing scope owns.
                    let origin = if init.as_ref().is_some_and(gossamer_hir::is_capture_env_load) {
                        Origin::Outer
                    } else {
                        origin
                    };
                    self.bind(pattern, origin);
                }
                HirStmtKind::Expr { expr, .. } => {
                    self.expr(expr);
                }
                HirStmtKind::Defer(_) | HirStmtKind::Item(_) => {
                    self.reject(RegionReject::DeferGoOrItem);
                }
            }
        }
        let origin = b.tail.as_ref().map_or(Origin::Fresh, |t| self.expr(t));
        self.locals = saved;
        origin
    }

    fn bind(&mut self, pattern: &gossamer_hir::HirPat, origin: Origin) {
        let mut names = Vec::new();
        pat_binding_names(pattern, &mut names);
        for name in names {
            self.locals.insert(name, origin);
        }
    }

    /// The origin of a value with `ty` derived from parts of `origin`.
    fn of_type(&self, ty: Ty, origin: Origin) -> Origin {
        if is_copy_ty(self.tcx, ty) {
            Origin::Fresh
        } else {
            origin
        }
    }

    /// Rejects a body that builds a value of `ty` keeping a heap-only object
    /// inside region storage.
    fn reject_stranding(&mut self, ty: Ty) {
        if strands_heap_child(self.tcx, ty) {
            self.reject(RegionReject::StrandedChild);
        }
    }

    /// Requires a non-Copy value placed inside something the region builds
    /// to be fresh, so no region object ends up holding an outer share.
    fn require_fresh(&mut self, arg: &HirExpr, origin: Origin) {
        if origin == Origin::Outer && !is_copy_ty(self.tcx, arg.ty) {
            self.reject(RegionReject::EscapingArg);
        }
    }

    /// Whether `e` is a place rooted in a binding the body built fresh.
    fn fresh_place(&self, e: &HirExpr) -> bool {
        place_root_name(e).is_some_and(|root| self.locals.get(root) == Some(&Origin::Fresh))
    }

    /// Walks `e`, checking every rule, and answers the origin of its value.
    fn expr(&mut self, e: &HirExpr) -> Origin {
        let origin = self.expr_inner(e);
        self.of_type(e.ty, origin)
    }

    fn expr_inner(&mut self, e: &HirExpr) -> Origin {
        match &e.kind {
            HirExprKind::Literal(_) | HirExprKind::Placeholder => Origin::Fresh,
            // A read of a heap static takes a counted copy outside region
            // storage, which the region's bulk free would never give back.
            HirExprKind::Path { def: Some(def), .. } if self.effects.is_heap_static(*def) => {
                self.reject(RegionReject::StaticRead);
                Origin::Outer
            }
            HirExprKind::Path { segments, .. } => match segments.as_slice() {
                [only] => self
                    .locals
                    .get(&only.name)
                    .copied()
                    .unwrap_or(Origin::Outer),
                _ => Origin::Outer,
            },
            HirExprKind::Return(value) => {
                let value_origin = value.as_ref().map(|v| (self.expr(v), v.ty));
                self.exit(value_origin);
                Origin::Fresh
            }
            HirExprKind::Break { value, label } => {
                let value_origin = value.as_ref().map(|v| (self.expr(v), v.ty));
                if !self.targets_inner_loop(label.as_deref()) {
                    self.exit(value_origin);
                }
                Origin::Fresh
            }
            HirExprKind::Continue { label } => {
                if !self.targets_inner_loop(label.as_deref()) {
                    self.exit(None);
                }
                Origin::Fresh
            }
            HirExprKind::Select { .. }
            | HirExprKind::Closure { .. }
            | HirExprKind::LiftedClosure { .. } => {
                self.reject(RegionReject::EarlyExitOrCapture);
                Origin::Outer
            }
            HirExprKind::Loop { body, label } => {
                let shape = detect_for_loop(body);
                let inner_body = shape.as_ref().map_or(&**body, |s| s.body);
                self.nested_loop(inner_body, label.clone(), |this| {
                    if let Some(shape) = &shape {
                        let iter = this.expr(shape.iter_expr);
                        this.bind(shape.loop_pat, iter);
                    }
                    this.expr(inner_body);
                });
                Origin::Outer
            }
            HirExprKind::While {
                condition,
                body,
                label,
            } => {
                self.nested_loop(body, label.clone(), |this| {
                    this.expr(condition);
                    this.expr(body);
                });
                Origin::Fresh
            }
            // Projecting a captured value out of the closure environment is a
            // load: it allocates nothing and cannot retain a region pointer.
            HirExprKind::Call { .. } if gossamer_hir::is_capture_env_load(e) => Origin::Outer,
            HirExprKind::Call { callee, args } => self.call(e, callee, args),
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => self.method_call(e, receiver, &name.name, args),
            HirExprKind::Assign { place, value } => {
                let value_origin = self.expr(value);
                self.expr(place);
                if !is_copy_ty(self.tcx, place.ty)
                    && !(self.fresh_place(place) && value_origin == Origin::Fresh)
                {
                    self.reject(RegionReject::HeapAssign);
                }
                Origin::Fresh
            }
            HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                self.expr(receiver)
            }
            HirExprKind::Index { base, index } => {
                self.expr(index);
                self.expr(base)
            }
            HirExprKind::Unary { operand, .. } => self.expr(operand),
            HirExprKind::Cast { value, .. } => self.expr(value),
            HirExprKind::Binary { lhs, rhs, .. } => {
                let l = self.expr(lhs);
                let r = self.expr(rhs);
                l.join(r)
            }
            HirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expr(condition);
                let t = self.expr(then_branch);
                let f = else_branch.as_ref().map_or(Origin::Fresh, |b| self.expr(b));
                t.join(f)
            }
            HirExprKind::Match { scrutinee, arms } => {
                let scrutinee_origin = self.expr(scrutinee);
                let mut origin = Origin::Fresh;
                for arm in arms {
                    let saved = self.locals.clone();
                    self.bind(&arm.pattern, scrutinee_origin);
                    if let Some(g) = &arm.guard {
                        self.expr(g);
                    }
                    origin = origin.join(self.expr(&arm.body));
                    self.locals = saved;
                }
                origin
            }
            HirExprKind::Block(b) => self.block(b),
            HirExprKind::Tuple(items) => items
                .iter()
                .fold(Origin::Fresh, |acc, i| acc.join(self.expr(i))),
            HirExprKind::Array(arr) => {
                if self.is_alloc_ty(e.ty) {
                    self.allocates = true;
                }
                self.reject_stranding(e.ty);
                let heap = matches!(self.tcx.kind_of(e.ty), TyKind::Vec(_) | TyKind::Slice(_));
                let items: Vec<&HirExpr> = match arr {
                    gossamer_hir::HirArrayExpr::List(items) => items.iter().collect(),
                    gossamer_hir::HirArrayExpr::Repeat { value, count } => {
                        self.expr(count);
                        vec![&**value]
                    }
                };
                let mut origin = Origin::Fresh;
                for item in items {
                    let o = self.expr(item);
                    if heap {
                        self.require_fresh(item, o);
                    }
                    origin = origin.join(o);
                }
                origin
            }
            HirExprKind::Range { start, end, .. } => {
                let s = start.as_ref().map_or(Origin::Fresh, |s| self.expr(s));
                let en = end.as_ref().map_or(Origin::Fresh, |en| self.expr(en));
                s.join(en)
            }
        }
    }

    /// A `break`, `continue`, or `return` leaving the body. Lowering pops the
    /// region on the edge, so the edge is admitted when the body is a loop
    /// body and the value it carries out holds no region storage.
    fn exit(&mut self, value: Option<(Origin, Ty)>) {
        if !self.exits_allowed {
            self.reject(RegionReject::EarlyExitOrCapture);
            return;
        }
        if let Some((_, ty)) = value
            && !is_copy_ty(self.tcx, ty)
        {
            self.reject(RegionReject::EarlyExitOrCapture);
        }
    }

    fn targets_inner_loop(&self, label: Option<&str>) -> bool {
        match label {
            None => !self.inner_loops.is_empty(),
            Some(l) => self
                .inner_loops
                .iter()
                .any(|inner| inner.as_deref() == Some(l)),
        }
    }

    /// A loop nested in the body. It is admitted when its own body is
    /// regioned or allocates nothing - so each inner iteration's temporaries
    /// are freed as they would be without the outer region - and when it
    /// keeps every rule of the outer body too.
    fn nested_loop(
        &mut self,
        inner_body: &HirExpr,
        label: Option<String>,
        walk: impl FnOnce(&mut Self),
    ) {
        let inner = LoopEligibility::new(self.tcx, self.effects).decide(inner_body);
        if matches!(inner, RegionDecision::Reject(..)) {
            self.reject(RegionReject::NestedLoop);
        }
        // What the inner loop allocates lands in its own region, so it does
        // not make the outer body worth a region of its own.
        let allocates = self.allocates;
        let saved = self.locals.clone();
        self.inner_loops.push(label);
        walk(self);
        self.inner_loops.pop();
        self.locals = saved;
        self.allocates = allocates;
    }

    fn call(&mut self, e: &HirExpr, callee: &HirExpr, args: &[HirExpr]) -> Origin {
        if self.is_alloc_ty(e.ty) {
            self.allocates = true;
        }
        self.reject_stranding(e.ty);
        // Arguments of a call that never returns (a panic's message) are built
        // only on a path that ends the iteration, so they do not make the body
        // worth a region.
        let allocates = self.allocates;
        let origins: Vec<Origin> = args.iter().map(|a| self.expr(a)).collect();
        if diverges(self.tcx, e, callee) {
            self.allocates = allocates;
        }
        match &callee.kind {
            HirExprKind::Path {
                def: Some(d),
                segments,
            } => {
                if let Some(summary) = self.effects.of_fn(*d) {
                    if summary.escapes {
                        self.reject_at(RegionReject::UnsafeCallee, Some(path_text(segments)));
                    }
                    if summary.strands {
                        self.reject_at(RegionReject::StrandedChild, Some(path_text(segments)));
                    }
                    if summary.loop_garbage {
                        self.reject_at(RegionReject::GarbageCallee, Some(path_text(segments)));
                    }
                    for (pos, (arg, origin)) in args.iter().zip(&origins).enumerate() {
                        if *origin == Origin::Outer
                            && !is_copy_ty(self.tcx, arg.ty)
                            && !summary.param(pos).leaves_untouched()
                        {
                            self.reject_at(RegionReject::EscapingArg, Some(path_text(segments)));
                        }
                    }
                } else {
                    // A variant or tuple-struct constructor builds a value
                    // holding its arguments.
                    for (arg, origin) in args.iter().zip(&origins) {
                        self.require_fresh(arg, *origin);
                    }
                }
                Origin::Fresh
            }
            HirExprKind::Path {
                def: None,
                segments,
            } => match std_call(segments) {
                StdCall::Reads => Origin::Fresh,
                StdCall::Projects => {
                    let origin = origins.iter().fold(Origin::Fresh, |a, o| a.join(*o));
                    if origin == Origin::Outer && !is_copy_ty(self.tcx, e.ty) {
                        self.reject_at(RegionReject::OuterShare, Some(path_text(segments)));
                    }
                    origin
                }
                StdCall::Builds => {
                    for (arg, origin) in args.iter().zip(&origins) {
                        self.require_fresh(arg, *origin);
                    }
                    Origin::Fresh
                }
                StdCall::Unknown => {
                    self.reject_at(RegionReject::UnresolvedCallee, Some(path_text(segments)));
                    Origin::Outer
                }
            },
            _ => {
                self.expr(callee);
                self.reject(RegionReject::UnresolvedCallee);
                Origin::Outer
            }
        }
    }

    fn method_call(
        &mut self,
        e: &HirExpr,
        receiver: &HirExpr,
        name: &str,
        args: &[HirExpr],
    ) -> Origin {
        if self.is_alloc_ty(e.ty) {
            self.allocates = true;
        }
        self.reject_stranding(e.ty);
        let recv_origin = self.expr(receiver);
        let origins: Vec<Origin> = args.iter().map(|a| self.expr(a)).collect();
        let arity = args.len() + 1;
        let builtin = is_builtin_data(self.tcx, receiver.ty) || is_automatic_method(name);
        let detail = || Some(format!(".{name}()"));
        if let Some(summary) = self
            .effects
            .of_method_call(self.tcx, receiver.ty, name, arity)
        {
            if summary.escapes {
                self.reject_at(RegionReject::UnsafeCallee, detail());
            }
            if summary.strands {
                self.reject_at(RegionReject::StrandedChild, detail());
            }
            if summary.loop_garbage {
                self.reject_at(RegionReject::GarbageCallee, detail());
            }
            let operands = std::iter::once((receiver, recv_origin))
                .chain(args.iter().zip(origins.iter().copied()));
            for (pos, (operand, origin)) in operands.enumerate() {
                if origin == Origin::Outer
                    && !is_copy_ty(self.tcx, operand.ty)
                    && !summary.param(pos).leaves_untouched()
                {
                    self.reject_at(RegionReject::EscapingArg, detail());
                }
            }
        } else if !builtin {
            self.reject_at(RegionReject::MethodCall, detail());
            return Origin::Outer;
        }
        if !builtin {
            return Origin::Fresh;
        }
        if is_mutating_method_name(name) {
            // Growing an outer container allocates its new storage in the
            // region, and an argument stored into a fresh one must not hold
            // an outer share.
            if !self.fresh_place(receiver) && !is_copy_ty(self.tcx, receiver.ty) {
                self.reject_at(RegionReject::MethodCall, detail());
            }
            for (arg, origin) in args.iter().zip(&origins) {
                self.require_fresh(arg, *origin);
            }
            return Origin::Fresh;
        }
        if cannot_carry(self.tcx, e.ty) && !matches!(self.tcx.kind_of(e.ty), TyKind::String) {
            return Origin::Fresh;
        }
        let origin = origins.iter().fold(recv_origin, |a, o| a.join(*o));
        if origin == Origin::Outer && !is_copy_ty(self.tcx, e.ty) {
            self.reject_at(RegionReject::OuterShare, detail());
        }
        origin
    }
}

/// A path as written, for a diagnostic.
fn path_text(segments: &[gossamer_ast::Ident]) -> String {
    segments
        .iter()
        .map(|s| s.name.as_str())
        .collect::<Vec<_>>()
        .join("::")
}

/// Whether `callee` is the prelude's `spawn`, not a function of that name.
fn is_spawn(callee: &HirExpr) -> bool {
    matches!(&callee.kind, HirExprKind::Path { def: None, segments }
        if matches!(segments.as_slice(), [only] if only.name == "spawn"))
}

/// Per-parameter "the callee only reads this, and nothing derived from it
/// outlives the call" summary, keyed by callee.
///
/// A by-value container argument, and every growable field an aggregate one
/// carries, is cloned at the call site so the callee's value is its own. That
/// clone is observable only when the callee can write the parameter or let it
/// escape; when it can do neither, the argument may cross as the handle and
/// the copy is pure cost - which is quadratic when the caller passes a large
/// collection inside a loop, and scales with the field rather than with the
/// work when it passes a struct that holds one.
///
/// Conservative on every axis: the parameter must be an immutable binding of a
/// container or aggregate type, the callee must answer a value that cannot
/// carry it, and every mention of the name in the body must sit in a read-only
/// place position. Anything else - a mention as an argument, in the tail
/// expression, on either side of an assignment, inside a literal - keeps the
/// clone. A field read is the one projection that stays read-only: it reaches
/// the parameter's storage only when the field's own type can carry it.
/// Whether a parameter stays inside its call is a property of that parameter,
/// so it is answered per parameter: a helper that writes through one `&mut`
/// parameter still only reads the collection handed to another.
pub fn collect_shareable_params(program: &HirProgram, tcx: &TyCtxt) -> ShareSummaries {
    let mut out: Summaries<'_> = HashMap::new();
    let mut pending: Vec<(FnKey<'_>, usize, Vec<Forward<'_>>)> = Vec::new();
    let mut fns: Vec<(Option<DefId>, &HirFn)> = Vec::new();
    let lifted: HashMap<&str, &HirFn> = program
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            HirItemKind::Fn(f) if item.def.is_none() => Some((f.name.name.as_str(), f)),
            _ => None,
        })
        .collect();
    for item in &program.items {
        let HirItemKind::Fn(f) = &item.kind else {
            continue;
        };
        fns.push((item.def, f));
        let Some(body) = &f.body else {
            continue;
        };
        let key = item
            .def
            .map_or(FnKey::Closure(f.name.name.as_str()), FnKey::Def);
        // Whether the answer's type can carry the parameter's storage out of
        // the call: a scalar or a `String` cannot, anything else can. It
        // decides what a mention in a returned expression means. A function
        // that answers a container still only reads a parameter it never
        // returns, which is the shape a worker that builds a fresh collection
        // from one it reads has.
        let ret_carries = answer_carries(tcx, f);
        let mut flags: Vec<ParamShare> = Vec::with_capacity(f.params.len());
        for (idx, p) in f.params.iter().enumerate() {
            let shareable = 'param: {
                let gossamer_hir::HirPatKind::Binding {
                    name,
                    mutable: false,
                } = &p.pattern.kind
                else {
                    break 'param ParamShare::Never;
                };
                if !matches!(
                    tcx.kind_of(p.ty),
                    TyKind::Vec(_)
                        | TyKind::Slice(_)
                        | TyKind::Array { .. }
                        | TyKind::HashMap { .. }
                        | TyKind::Adt { .. }
                        | TyKind::Tuple(_)
                ) {
                    break 'param ParamShare::Never;
                }
                let mut scan = ShareScan::new(
                    tcx,
                    &lifted,
                    f,
                    vec![name.name.as_str().to_string()],
                    ret_carries,
                );
                scan.settle(|scan| scan.block(&body.block, false, ret_carries));
                if scan.escaped {
                    break 'param ParamShare::Never;
                }
                pending.push((key, idx, std::mem::take(&mut scan.forwards)));
                match (scan.carried, scan.copy_params.is_empty()) {
                    (false, _) => ParamShare::WhenCopy(scan.copy_params),
                    (true, true) => ParamShare::Carried,
                    (true, false) => ParamShare::Never,
                }
            };
            flags.push(shareable);
        }
        out.insert(key, flags);
    }
    let values = FnValues::collect(program, tcx, &lifted);
    // A parameter that is only forwarded is shareable exactly when every
    // position it reaches is, and carried when one of them carries it into
    // an answer that reaches this function's own. The pass starts from each
    // body's own answer and lowers one whose targets have been lowered, until
    // nothing changes - so a chain of read-only helpers stays shareable the
    // whole way down, and mutual recursion that only forwards settles rather
    // than falsifying itself.
    let mut answers = AnswerScans::new(tcx, &lifted, &values);
    loop {
        let mut changed = false;
        for (key, idx, forwards) in &pending {
            let current = &out[key][*idx];
            if *current == ParamShare::Never {
                continue;
            }
            let reach = forwards.iter().fold(Reach::Read, |reach, f| {
                reach.join(answers.forward_reach(f, &out))
            });
            let next = match (reach, current) {
                (Reach::Read, _) | (Reach::Answer, ParamShare::Carried) => continue,
                (Reach::Answer, ParamShare::WhenCopy(conditions)) if conditions.is_empty() => {
                    ParamShare::Carried
                }
                _ => ParamShare::Never,
            };
            out.get_mut(key).expect("summary present")[*idx] = next;
            changed = true;
        }
        if !changed {
            break;
        }
    }
    let (carried_args, shared_fields) = carried_call_args(&fns, &out, &mut answers, tcx);
    let value_calls = value_call_shares(&fns, &out, &mut answers);
    ShareSummaries {
        params: out
            .into_iter()
            .filter_map(|(key, flags)| match key {
                FnKey::Def(def) => Some((def, flags)),
                FnKey::Closure(_) => None,
            })
            .collect(),
        carried_args,
        shared_fields,
        value_calls,
    }
}

/// What the share analysis answers for a program.
#[derive(Debug, Default)]
pub struct ShareSummaries {
    /// Per-parameter summary, keyed by callee.
    pub params: HashMap<DefId, Vec<ParamShare>>,
    /// `(call, argument index)` for each argument a caller may hand a
    /// [`ParamShare::Carried`] parameter without a copy: nothing writes the
    /// argument, and the call's answer is only read.
    pub carried_args: HashSet<(HirId, usize)>,
    /// `(literal, field)` for each field value of a struct literal that may
    /// take its value's storage without a copy: nothing writes the value, and
    /// the literal is only read. `field` counts the
    /// literal's `name: value` pairs as written.
    pub shared_fields: HashSet<(HirId, usize)>,
    /// `(call, argument index)` for each argument of a call through a
    /// function value that every function the value can be only reads.
    pub value_calls: HashSet<(HirId, usize)>,
}

impl ShareSummaries {
    /// The per-parameter summary of `def`.
    #[must_use]
    pub fn get(&self, def: &DefId) -> Option<&Vec<ParamShare>> {
        self.params.get(def)
    }

    /// Whether argument `idx` of the call `call` crosses as the caller's own
    /// storage into a parameter the callee carries into its answer.
    #[must_use]
    pub fn shares_carried_arg(&self, call: HirId, idx: usize) -> bool {
        self.carried_args.contains(&(call, idx))
    }

    /// Whether argument `idx` of `call`, a call through a function value,
    /// crosses as the caller's own storage.
    #[must_use]
    pub fn shares_with_value(&self, call: HirId, idx: usize) -> bool {
        self.value_calls.contains(&(call, idx))
    }

    /// Whether the value written as pair `field` of the struct literal
    /// `literal` is stored without a copy of its own.
    #[must_use]
    pub fn shares_literal_field(&self, literal: HirId, field: usize) -> bool {
        self.shared_fields.contains(&(literal, field))
    }
}

/// Whether `f`'s answer can carry a parameter's storage out of the call.
fn answer_carries(tcx: &TyCtxt, f: &HirFn) -> bool {
    !f.ret.is_none_or(|ret| cannot_carry(tcx, ret))
}

/// Where the storage a walk follows ends up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    /// Only read.
    Read,
    /// Read, and held by the function's answer.
    Answer,
    /// Written, kept, or handed somewhere the analysis does not follow.
    Escape,
}

impl Reach {
    fn join(self, other: Self) -> Self {
        self.max(other)
    }
}

/// What the analysis has answered so far, per function and parameter.
type Summaries<'a> = HashMap<FnKey<'a>, Vec<ParamShare>>;

/// Who a call hands its arguments to.
#[derive(Clone, Copy, Debug)]
enum Callee<'a> {
    Named(DefId),
    /// Whatever function a value of this signature is.
    Value(&'a FnSig),
}

/// The argument at `position` of the call `call`, written in `owner`, that
/// is the walked storage or a projection of it.
#[derive(Clone, Copy, Debug)]
struct Forward<'a> {
    callee: Callee<'a>,
    position: usize,
    call: HirId,
    owner: &'a HirFn,
    /// Recorded in the body of a closure the walked function only calls: an
    /// answer reaching that closure's own answer goes wherever the call's
    /// value goes, which the walk does not follow.
    in_closure: bool,
}

/// What a call's answer does inside the function that makes it: `None` when
/// the answer escapes; otherwise whether it reaches the function's own answer,
/// and the forwards it takes part in.
type AnswerUse<'a> = Option<(bool, Vec<Forward<'a>>)>;

/// `(call or literal, argument or field)` positions of the program.
type ExprPositions = HashSet<(HirId, usize)>;

/// What a call's answer does inside the function that makes it, per call.
struct AnswerScans<'a> {
    tcx: &'a TyCtxt,
    lifted: &'a HashMap<&'a str, &'a HirFn>,
    values: &'a FnValues<'a>,
    cache: HashMap<(usize, HirId), AnswerUse<'a>>,
}

impl<'a> AnswerScans<'a> {
    fn new(
        tcx: &'a TyCtxt,
        lifted: &'a HashMap<&'a str, &'a HirFn>,
        values: &'a FnValues<'a>,
    ) -> Self {
        Self {
            tcx,
            lifted,
            values,
            cache: HashMap::new(),
        }
    }

    fn scan(&mut self, owner: &'a HirFn, call: HirId) -> AnswerUse<'a> {
        let key = (std::ptr::from_ref(owner) as usize, call);
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }
        let answer = owner.body.as_ref().and_then(|body| {
            let ret_carries = answer_carries(self.tcx, owner);
            let mut scan = ShareScan::new(self.tcx, self.lifted, owner, Vec::new(), ret_carries);
            scan.tracked_expr = Some(call);
            scan.settle(|scan| scan.block(&body.block, false, ret_carries));
            (!scan.escaped && scan.copy_params.is_empty()).then_some((scan.carried, scan.forwards))
        });
        self.cache.insert(key, answer.clone());
        answer
    }

    /// Where storage handed to `f`'s callee position ends up.
    fn forward_reach(&mut self, f: &Forward<'a>, out: &Summaries<'a>) -> Reach {
        let callee = match f.callee {
            Callee::Named(def) => FnKey::Def(def),
            Callee::Value(sig) if self.value_only_reads(sig, f.position, out) => {
                return Reach::Read;
            }
            Callee::Value(_) => return Reach::Escape,
        };
        match out.get(&callee).and_then(|flags| flags.get(f.position)) {
            Some(ParamShare::WhenCopy(conditions)) if conditions.is_empty() => Reach::Read,
            Some(ParamShare::Carried) => match self.answer_reach(f.owner, f.call, out) {
                Reach::Answer if f.in_closure => Reach::Escape,
                reach => reach,
            },
            _ => Reach::Escape,
        }
    }

    /// Whether every function a value of signature `sig` can be only reads the
    /// parameter it is handed at `position`.
    fn value_only_reads(&self, sig: &FnSig, position: usize, out: &Summaries<'a>) -> bool {
        self.values
            .reached(self.tcx, &sig.inputs)
            .is_some_and(|keys| {
                keys.into_iter().all(|key| {
                    let share = self
                        .values
                        .declared_position(key, position, self.lifted)
                        .and_then(|at| out.get(&key)?.get(at));
                    matches!(share, Some(ParamShare::WhenCopy(c)) if c.is_empty())
                })
            })
    }

    /// Where the answer of `call`, made in `owner`, ends up.
    fn answer_reach(&mut self, owner: &'a HirFn, call: HirId, out: &Summaries<'a>) -> Reach {
        let Some((carried, forwards)) = self.scan(owner, call) else {
            return Reach::Escape;
        };
        let own = if carried { Reach::Answer } else { Reach::Read };
        forwards
            .iter()
            .fold(own, |reach, f| reach.join(self.forward_reach(f, out)))
    }
}

/// The signature `call` is made through when its callee is a function value:
/// a binding of `owner`, or an expression answering one. Any other name is
/// the function itself.
fn value_signature<'a>(tcx: &'a TyCtxt, owner: &HirFn, callee: &HirExpr) -> Option<&'a FnSig> {
    if let HirExprKind::Path { segments, def } = &callee.kind {
        let [only] = segments.as_slice() else {
            return None;
        };
        if def.is_some() || binding_sites(owner, &only.name).is_empty() {
            return None;
        }
    }
    called_signature(tcx, callee)
}

/// Every argument a call through a function value may hand over as its own
/// storage, because whichever function the value is only reads it.
fn value_call_shares<'a>(
    fns: &[(Option<DefId>, &'a HirFn)],
    out: &Summaries<'a>,
    answers: &mut AnswerScans<'a>,
) -> ExprPositions {
    let mut shared: ExprPositions = HashSet::new();
    let mut kept: ExprPositions = HashSet::new();
    for (_, f) in fns {
        let Some(body) = &f.body else { continue };
        for_each_expr_in_block(&body.block, &mut |e| {
            let HirExprKind::Call { callee, args } = &e.kind else {
                return;
            };
            let Some(sig) = value_signature(answers.tcx, f, callee) else {
                return;
            };
            for idx in 0..args.len() {
                // An id met twice names two copies of one call, which share
                // only where both do.
                if answers.value_only_reads(sig, idx, out) {
                    shared.insert((e.id, idx));
                } else {
                    kept.insert((e.id, idx));
                }
            }
        });
    }
    shared.retain(|position| !kept.contains(position));
    shared
}

/// Every argument a caller may hand a carried parameter as its own storage:
/// the argument is a binding nothing writes or keeps, or a projection of one,
/// and the call's answer is only read. An answer that reaches this function's
/// own answer is not shared: the storage could reach that answer twice, as
/// two values a caller may then write separately. A call whose id appears
/// twice in the program is left out, since the two copies may sit where
/// their answers are used differently.
fn carried_call_args<'a>(
    fns: &[(Option<DefId>, &'a HirFn)],
    out: &Summaries<'a>,
    answers: &mut AnswerScans<'a>,
    tcx: &TyCtxt,
) -> (ExprPositions, ExprPositions) {
    let mut calls: Vec<(Option<DefId>, &'a HirFn, &'a HirExpr)> = Vec::new();
    for &(def, f) in fns {
        if let Some(body) = &f.body {
            for_each_expr_in_block(&body.block, &mut |e| {
                if matches!(e.kind, HirExprKind::Call { .. }) {
                    calls.push((def, f, e));
                }
            });
        }
    }
    let mut seen: HashMap<HirId, usize> = HashMap::new();
    for (_, _, call) in &calls {
        *seen.entry(call.id).or_default() += 1;
    }
    let mut carried = HashSet::new();
    let mut shared_fields = HashSet::new();
    for (def, f, call) in calls {
        let HirExprKind::Call { callee, args } = &call.kind else {
            continue;
        };
        if seen.get(&call.id) != Some(&1) {
            continue;
        }
        if let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
            && matches!(segments.as_slice(), [only] if only.name == "__struct")
        {
            let containers: Vec<(usize, &HirExpr)> = args
                .iter()
                .skip(2)
                .step_by(2)
                .enumerate()
                .filter(|(_, value)| {
                    !matches!(
                        tcx.kind_of(value.ty),
                        TyKind::String
                            | TyKind::Int(_)
                            | TyKind::Float(_)
                            | TyKind::Bool
                            | TyKind::Char
                            | TyKind::Unit
                    ) && projection_root(value).is_some()
                })
                .collect();
            if !containers.is_empty() && answers.answer_reach(f, call.id, out) == Reach::Read {
                for (field, value) in containers {
                    if argument_root_unwritten(f, def, value, out, answers) {
                        shared_fields.insert((call.id, field));
                    }
                }
            }
            continue;
        }
        let HirExprKind::Path {
            def: Some(target), ..
        } = &callee.kind
        else {
            continue;
        };
        let Some(flags) = out.get(&FnKey::Def(*target)) else {
            continue;
        };
        for (idx, arg) in args.iter().enumerate() {
            if flags.get(idx) != Some(&ParamShare::Carried) {
                continue;
            }
            if answers.answer_reach(f, call.id, out) != Reach::Read {
                break;
            }
            if argument_root_unwritten(f, def, arg, out, answers) {
                carried.insert((call.id, idx));
            }
        }
    }
    (carried, shared_fields)
}

/// Every expression under `block`, outermost first.
fn for_each_expr_in_block<'a>(block: &'a HirBlock, visit: &mut impl FnMut(&'a HirExpr)) {
    gossamer_hir::for_each_child_expr_in_block(block, &mut |e| for_each_expr(e, visit));
}

fn for_each_expr<'a>(e: &'a HirExpr, visit: &mut impl FnMut(&'a HirExpr)) {
    visit(e);
    gossamer_hir::for_each_child_expr(e, &mut |child| for_each_expr(child, visit));
}

/// The binding a projection chain (`a`, `a.f`, `a[i].g`) reads from.
fn projection_root(e: &HirExpr) -> Option<&str> {
    match &e.kind {
        HirExprKind::Path {
            segments,
            def: None,
        } => match segments.as_slice() {
            [only] => Some(only.name.as_str()),
            _ => None,
        },
        HirExprKind::Field { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::Index { base: receiver, .. } => projection_root(receiver),
        _ => None,
    }
}

/// Where a name is bound inside a function.
enum BindingSite<'a> {
    /// Parameter `index`, bound by a plain immutable name.
    Param(usize),
    /// `let name = init` at `at` in `block`.
    Let { block: &'a HirBlock, at: usize },
    /// Any other binding: a pattern, a `mut` binding, a match arm.
    Other,
}

/// Every place `f` binds `name`.
fn binding_sites<'a>(f: &'a HirFn, name: &str) -> Vec<BindingSite<'a>> {
    let mut sites = Vec::new();
    for (idx, p) in f.params.iter().enumerate() {
        let mut names = Vec::new();
        pat_binding_names(&p.pattern, &mut names);
        if names.iter().any(|n| n == name) {
            sites.push(match &p.pattern.kind {
                gossamer_hir::HirPatKind::Binding { mutable: false, .. } => BindingSite::Param(idx),
                _ => BindingSite::Other,
            });
        }
    }
    if let Some(body) = &f.body {
        collect_binding_sites(&body.block, name, &mut sites);
    }
    sites
}

fn collect_binding_sites<'a>(block: &'a HirBlock, name: &str, sites: &mut Vec<BindingSite<'a>>) {
    for (at, stmt) in block.stmts.iter().enumerate() {
        match &stmt.kind {
            HirStmtKind::Let { pattern, init, .. } => {
                let mut names = Vec::new();
                pat_binding_names(pattern, &mut names);
                if names.iter().any(|n| n == name) {
                    sites.push(match &pattern.kind {
                        gossamer_hir::HirPatKind::Binding { mutable: false, .. } => {
                            BindingSite::Let { block, at }
                        }
                        _ => BindingSite::Other,
                    });
                }
                if let Some(init) = init {
                    collect_expr_binding_sites(init, name, sites);
                }
            }
            HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => {
                collect_expr_binding_sites(expr, name, sites);
            }
            HirStmtKind::Item(_) => {}
        }
    }
    if let Some(tail) = &block.tail {
        collect_expr_binding_sites(tail, name, sites);
    }
}

fn collect_expr_binding_sites<'a>(e: &'a HirExpr, name: &str, sites: &mut Vec<BindingSite<'a>>) {
    let binds = |pattern: &HirPat| {
        let mut names = Vec::new();
        pat_binding_names(pattern, &mut names);
        names.iter().any(|n| n == name)
    };
    match &e.kind {
        HirExprKind::Block(block) => return collect_binding_sites(block, name, sites),
        HirExprKind::Match { arms, .. } if arms.iter().any(|arm| binds(&arm.pattern)) => {
            sites.push(BindingSite::Other);
        }
        HirExprKind::Closure { params, .. } if params.iter().any(|p| binds(&p.pattern)) => {
            sites.push(BindingSite::Other);
        }
        HirExprKind::Select { arms }
            if arms.iter().any(|arm| match &arm.op {
                gossamer_hir::HirSelectOp::Recv { pattern, .. } => binds(pattern),
                _ => false,
            }) =>
        {
            sites.push(BindingSite::Other);
        }
        _ => {}
    }
    gossamer_hir::for_each_child_expr(e, &mut |child| {
        collect_expr_binding_sites(child, name, sites);
    });
}

/// Whether the storage `arg` reads is never written or kept by `f`: `arg`
/// is a projection of a binding `f` binds once, which is a parameter the
/// summary keeps read-only, a `let` of such a binding's projection, or a
/// `let` whose own value nothing in its scope writes or keeps.
fn argument_root_unwritten<'a>(
    f: &'a HirFn,
    def: Option<DefId>,
    arg: &HirExpr,
    out: &Summaries<'a>,
    answers: &mut AnswerScans<'a>,
) -> bool {
    let mut current = arg;
    // Each step moves to the binding an earlier `let` read from, and a name
    // bound twice stops the walk, so the chain ends.
    loop {
        let Some(root) = projection_root(current) else {
            return false;
        };
        let sites = binding_sites(f, root);
        let [site] = sites.as_slice() else {
            return false;
        };
        match *site {
            BindingSite::Param(idx) => {
                return def
                    .and_then(|def| out.get(&FnKey::Def(def)))
                    .and_then(|flags| flags.get(idx))
                    .is_some_and(|share| {
                        matches!(share, ParamShare::Carried)
                            || matches!(share, ParamShare::WhenCopy(c) if c.is_empty())
                    });
            }
            BindingSite::Let { block, at } => {
                let HirStmtKind::Let {
                    init: Some(init), ..
                } = &block.stmts[at].kind
                else {
                    return false;
                };
                if projection_root(init).is_some() {
                    current = init;
                    continue;
                }
                let top = f
                    .body
                    .as_ref()
                    .is_some_and(|body| std::ptr::eq(&raw const body.block, block));
                let ret_carries = top && answer_carries(answers.tcx, f);
                let mut scan = ShareScan::new(
                    answers.tcx,
                    answers.lifted,
                    f,
                    vec![root.to_string()],
                    ret_carries,
                );
                scan.stmts_then_tail(
                    &block.stmts[at + 1..],
                    block.tail.as_deref(),
                    false,
                    ret_carries,
                );
                return !scan.escaped
                    && scan.copy_params.is_empty()
                    && scan
                        .forwards
                        .iter()
                        .all(|fw| answers.forward_reach(fw, out) != Reach::Escape);
            }
            BindingSite::Other => return false,
        }
    }
}

/// Whether a call reads its container arguments without keeping them: the
/// callee is a standard-library function of a stateless module, and the value
/// it answers has no field that could hold one of them.
fn std_call_reads_args(tcx: &TyCtxt, callee: &HirExpr, answer: Ty) -> bool {
    let HirExprKind::Path {
        segments,
        def: None,
    } = &callee.kind
    else {
        return false;
    };
    // The cleanup points: `__gos_keep(p)` holds a parameter to the end of its
    // call, and the releases give back a binding's own reference.
    if let [only] = segments.as_slice()
        && matches!(
            only.name.as_str(),
            "__gos_keep"
                | "__gos_release_binding"
                | "__gos_release_answered"
                | "__gos_release_scrutinee"
                | "__gos_run_cleanups"
        )
    {
        return true;
    }
    let [.., module, _] = segments.as_slice() else {
        return false;
    };
    STATELESS_STD_MODULES.contains(&module.name.as_str()) && cannot_carry(tcx, answer)
}

/// Whether a value of `ty` has nowhere to hold a container: a scalar, a
/// `String`, an `Option`, `Result`, tuple, or struct built only from those,
/// or an enum whose payloads are scalars and strings.
pub(crate) fn cannot_carry(tcx: &TyCtxt, ty: Ty) -> bool {
    cannot_carry_within(tcx, ty, 0)
}

/// [`cannot_carry`], `depth` levels into a value's fields: a struct holding
/// itself through a carrier is read as one that may carry.
fn cannot_carry_within(tcx: &TyCtxt, ty: Ty, depth: u32) -> bool {
    if depth > 8 {
        return false;
    }
    match tcx.kind_of(ty) {
        TyKind::Int(_)
        | TyKind::Float(_)
        | TyKind::Bool
        | TyKind::Char
        | TyKind::Unit
        | TyKind::String
        | TyKind::DynError => true,
        TyKind::Tuple(elems) => elems
            .iter()
            .all(|t| cannot_carry_within(tcx, *t, depth + 1)),
        TyKind::Adt { def, substs } if def.local == u32::MAX || def.local == u32::MAX - 1 => substs
            .types()
            .iter()
            .all(|t| cannot_carry_within(tcx, *t, depth + 1)),
        // A struct of such fields has nowhere to hold one either.
        TyKind::Adt { def, substs } if substs.types().is_empty() => {
            if let Some(fields) = tcx.struct_field_tys(*def) {
                return !fields.is_empty()
                    && fields
                        .iter()
                        .all(|t| cannot_carry_within(tcx, *t, depth + 1));
            }
            // Nor an enum whose payloads are scalars and strings: a `&mut`
            // match binds a number as a copy, so the node is replaced, never
            // written in place. A struct or tuple payload is bound as a
            // `&mut` and written inside the node, so it does not qualify.
            tcx.enum_variant_tys(*def).is_some_and(|variants| {
                variants.iter().flatten().all(|t| {
                    matches!(
                        tcx.kind_of(*t),
                        TyKind::Int(_)
                            | TyKind::Float(_)
                            | TyKind::Bool
                            | TyKind::Char
                            | TyKind::Unit
                            | TyKind::String
                    )
                })
            })
        }
        _ => false,
    }
}

/// Whether `method` on a receiver of `receiver_ty` answers elements copied
/// into storage of their own: `slice`, `to_vec`, or `clone` of a sequence of
/// scalars or strings.
pub(crate) fn fresh_copy_of(tcx: &TyCtxt, receiver_ty: Ty, method: &str) -> bool {
    if !FRESH_COPY_METHODS.contains(&method) {
        return false;
    }
    let elem = match tcx.kind_of(receiver_ty) {
        TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. } => *elem,
        _ => return false,
    };
    matches!(tcx.kind_of(elem), TyKind::String) || is_copy_ty(tcx, elem)
}

/// Whether every copy of a value of `ty` shares one counted object by design,
/// such as an `fs::File`, a channel end, or a struct with `impl Drop`, or an
/// `Option` of one. Handing one out of a call shares the object, which is
/// what a copy of it means, so it carries none of the parameter's own
/// storage.
pub(crate) fn is_shared_handle(tcx: &TyCtxt, ty: Ty) -> bool {
    if tcx.is_managed_handle(ty) {
        return true;
    }
    match tcx.kind_of(ty) {
        TyKind::Adt { def, .. } if tcx.is_drop_type(*def) => true,
        // `Option<T>` (sentinel `u32::MAX - 1`) of a handle.
        TyKind::Adt { def, substs } if def.local == u32::MAX - 1 => substs
            .types()
            .first()
            .is_some_and(|t| is_shared_handle(tcx, *t)),
        _ => false,
    }
}

/// Whether a parameter's storage stays inside its call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParamShare {
    /// The callee may write the parameter or let it outlive the call.
    Never,
    /// The callee only reads the parameter once each listed type parameter is
    /// instantiated with a copy type; an empty list holds for every call.
    WhenCopy(Vec<ParamIdx>),
    /// The callee only reads the parameter, and its answer may hold the
    /// parameter's storage. A caller shares the argument only where neither
    /// the argument nor the answer is written while the answer lives; see
    /// [`ShareSummaries::shares_carried_arg`].
    Carried,
}

impl ParamShare {
    /// Whether the parameter is shared at a call instantiating the callee's
    /// type parameters with `type_args`, indexed by parameter position.
    #[must_use]
    pub fn holds(&self, tcx: &TyCtxt, type_args: &[Option<Ty>]) -> bool {
        match self {
            Self::Never | Self::Carried => false,
            Self::WhenCopy(params) => params.iter().all(|idx| {
                type_args
                    .get(idx.0 as usize)
                    .copied()
                    .flatten()
                    .is_some_and(|ty| is_copy_ty(tcx, ty))
            }),
        }
    }
}

/// Methods whose arguments they only read: the argument's storage stays the
/// caller's, so handing a parameter to one is a read of that parameter rather
/// than a use that could keep it.
///
/// Every entry is a load-bearing claim in the same sense the non-capturing
/// runtime list is: a method that stored an argument, or answered something
/// that reaches it, would let a callee observe the caller's later writes.
const READ_ONLY_ARG_METHODS: &[&str] = &[
    "contains",
    "ends_with",
    "extend",
    "index_of",
    "push_json_quoted",
    "push_str",
    "push_utf8",
    "starts_with",
];

/// Sequence methods that answer the elements they read in a vector of its own.
const FRESH_COPY_METHODS: &[&str] = &["clone", "slice", "to_vec"];

/// Methods of an `Option`, a `Result`, a sequence, or a map that call the
/// callback they are handed while they run and keep nothing of it: what the
/// callback reaches it reaches during the call, and only through its answer
/// afterwards, which becomes part of the method's own answer.
const CALLING_METHODS: &[&str] = &[
    "all",
    "and_then",
    "any",
    "filter",
    "filter_map",
    "find",
    "is_none_or",
    "is_ok_and",
    "is_some_and",
    "map",
    "map_err",
    "map_or",
    "map_or_else",
    "or_else",
    "position",
    "unwrap_or_else",
];

/// Walks a body looking for any mention of one parameter outside a read-only
/// place position.
/// Whether every mention of `name` inside `e` is the callee of a call, so
/// the value it names is only ever called.
fn only_called(name: &str, e: &HirExpr) -> bool {
    if let HirExprKind::Path { segments, .. } = &e.kind {
        return !matches!(segments.as_slice(), [s] if s.name == name);
    }
    if let HirExprKind::Call { callee, args } = &e.kind
        && matches!(&callee.kind, HirExprKind::Path { segments, .. }
            if matches!(segments.as_slice(), [s] if s.name == name))
    {
        return args.iter().all(|a| only_called(name, a));
    }
    let mut ok = true;
    gossamer_hir::for_each_child_expr(e, &mut |child| ok = ok && only_called(name, child));
    ok
}

/// Whether `e` builds a vector of its own: a literal or `Vec::new()`.
fn is_fresh_vec(e: &HirExpr) -> bool {
    match &e.kind {
        HirExprKind::Array(_) => true,
        HirExprKind::Call { callee, args } if args.is_empty() => matches!(&callee.kind,
            HirExprKind::Path { segments, .. }
                if matches!(segments.as_slice(), [ty, f] if ty.name == "Vec" && f.name == "new")),
        _ => false,
    }
}

/// Whether the mutable vector `name` is only pushed onto and read in `stmts`
/// and `tail`: never written through, reassigned, changed by another method,
/// lent `&mut`, or captured by a closure.
fn accumulates_only(tcx: &TyCtxt, name: &str, stmts: &[HirStmt], tail: Option<&HirExpr>) -> bool {
    stmts.iter().all(|s| match &s.kind {
        HirStmtKind::Let { init, .. } => {
            init.as_ref().is_none_or(|e| accumulate_safe(tcx, name, e))
        }
        HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => {
            accumulate_safe(tcx, name, expr)
        }
        HirStmtKind::Item(_) => true,
    }) && tail.is_none_or(|e| accumulate_safe(tcx, name, e))
}

fn accumulate_safe(tcx: &TyCtxt, name: &str, e: &HirExpr) -> bool {
    match &e.kind {
        HirExprKind::Assign { place, value } => {
            !rooted_at(name, place)
                && accumulate_safe(tcx, name, place)
                && accumulate_safe(tcx, name, value)
        }
        HirExprKind::MethodCall {
            receiver,
            name: method,
            args,
            ..
        } => {
            let pushed = method.name == "push"
                && matches!(&receiver.kind, HirExprKind::Path { segments, .. }
                    if matches!(segments.as_slice(), [only] if only.name == name));
            if !pushed
                && rooted_at(name, receiver)
                && (is_mutating_method_name(&method.name) || is_user_adt(tcx, receiver.ty))
            {
                return false;
            }
            accumulate_safe(tcx, name, receiver)
                && args.iter().all(|a| accumulate_safe(tcx, name, a))
        }
        HirExprKind::Unary {
            op: gossamer_hir::HirUnaryOp::RefMut,
            operand,
        } if rooted_at(name, operand) => false,
        HirExprKind::Closure { .. } | HirExprKind::LiftedClosure { .. } => !mentions(name, e),
        HirExprKind::Path { .. } => true,
        _ => {
            let mut ok = true;
            gossamer_hir::for_each_child_expr(e, &mut |child| {
                ok = ok && accumulate_safe(tcx, name, child);
            });
            ok
        }
    }
}

/// Whether the mutable local `name` is only ever reassigned whole in `stmts`
/// and `tail`: never written through a field or element, handed to a method
/// that may change it, lent `&mut`, or captured by a closure.
fn reassigned_only(tcx: &TyCtxt, name: &str, stmts: &[HirStmt], tail: Option<&HirExpr>) -> bool {
    stmts.iter().all(|s| match &s.kind {
        HirStmtKind::Let { init, .. } => init.as_ref().is_none_or(|e| reassign_safe(tcx, name, e)),
        HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => reassign_safe(tcx, name, expr),
        HirStmtKind::Item(_) => true,
    }) && tail.is_none_or(|e| reassign_safe(tcx, name, e))
}

fn reassign_safe(tcx: &TyCtxt, name: &str, e: &HirExpr) -> bool {
    match &e.kind {
        HirExprKind::Assign { place, value } => {
            let whole = matches!(&place.kind, HirExprKind::Path { segments, .. }
                if matches!(segments.as_slice(), [only] if only.name == name));
            if whole {
                return reassign_safe(tcx, name, value);
            }
            !rooted_at(name, place)
                && reassign_safe(tcx, name, place)
                && reassign_safe(tcx, name, value)
        }
        HirExprKind::MethodCall {
            receiver,
            name: method,
            args,
            ..
        } => {
            // A user type's method may take `&mut self`, and the standard
            // containers say which of theirs do by name.
            if rooted_at(name, receiver)
                && (is_mutating_method_name(&method.name) || is_user_adt(tcx, receiver.ty))
            {
                return false;
            }
            reassign_safe(tcx, name, receiver) && args.iter().all(|a| reassign_safe(tcx, name, a))
        }
        HirExprKind::Unary {
            op: gossamer_hir::HirUnaryOp::RefMut,
            operand,
        } if rooted_at(name, operand) => false,
        HirExprKind::Closure { .. } | HirExprKind::LiftedClosure { .. } => !mentions(name, e),
        HirExprKind::Path { .. } => true,
        _ => {
            let mut ok = true;
            gossamer_hir::for_each_child_expr(e, &mut |child| {
                ok = ok && reassign_safe(tcx, name, child);
            });
            ok
        }
    }
}

/// Whether `e` is `name` or a field or element read of it.
fn rooted_at(name: &str, e: &HirExpr) -> bool {
    match &e.kind {
        HirExprKind::Path { segments, .. } => {
            matches!(segments.as_slice(), [only] if only.name == name)
        }
        HirExprKind::Field { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::Index { base: receiver, .. } => rooted_at(name, receiver),
        _ => false,
    }
}

/// Whether `name` appears anywhere inside `e`.
fn mentions(name: &str, e: &HirExpr) -> bool {
    if let HirExprKind::Path { segments, .. } = &e.kind {
        return matches!(segments.as_slice(), [only] if only.name == name);
    }
    let mut found = false;
    gossamer_hir::for_each_child_expr(e, &mut |child| found = found || mentions(name, child));
    found
}

/// Whether `ty` is a type the program declares, whose methods the walk does
/// not know.
fn is_user_adt(tcx: &TyCtxt, ty: Ty) -> bool {
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    // Built-in types sit at the top of the definition space.
    matches!(tcx.kind_of(ty), TyKind::Adt { def, .. } if def.local < u32::MAX - 256)
}

/// Whether every name `pattern` binds is bound immutably, by value.
fn binds_immutably(pattern: &HirPat) -> bool {
    use gossamer_hir::HirPatKind;
    match &pattern.kind {
        HirPatKind::Binding { mutable, .. } => !mutable,
        HirPatKind::At { mutable, sub, .. } => !mutable && binds_immutably(sub),
        HirPatKind::Ref { .. } => false,
        HirPatKind::Tuple(subs)
        | HirPatKind::Variant { fields: subs, .. }
        | HirPatKind::Or(subs) => subs.iter().all(binds_immutably),
        HirPatKind::Slice {
            prefix,
            rest,
            suffix,
        } => {
            prefix.iter().chain(suffix).all(binds_immutably)
                && rest.as_deref().is_none_or(binds_immutably)
        }
        HirPatKind::Struct { fields, .. } => fields
            .iter()
            .all(|field| field.pattern.as_ref().is_none_or(binds_immutably)),
        HirPatKind::Wildcard
        | HirPatKind::Literal(_)
        | HirPatKind::Range { .. }
        | HirPatKind::Rest => true,
    }
}

/// Every name `pattern` binds.
fn collect_binding_names(pattern: &HirPat, out: &mut Vec<String>) {
    use gossamer_hir::HirPatKind;
    match &pattern.kind {
        HirPatKind::Binding { name, .. } => out.push(name.name.as_str().to_string()),
        HirPatKind::At { name, sub, .. } => {
            out.push(name.name.as_str().to_string());
            collect_binding_names(sub, out);
        }
        HirPatKind::Ref { inner, .. } => collect_binding_names(inner, out),
        HirPatKind::Tuple(subs)
        | HirPatKind::Variant { fields: subs, .. }
        | HirPatKind::Or(subs) => {
            for sub in subs {
                collect_binding_names(sub, out);
            }
        }
        HirPatKind::Slice {
            prefix,
            rest,
            suffix,
        } => {
            for sub in prefix.iter().chain(suffix) {
                collect_binding_names(sub, out);
            }
            if let Some(rest) = rest {
                collect_binding_names(rest, out);
            }
        }
        HirPatKind::Struct { fields, .. } => {
            for field in fields {
                match &field.pattern {
                    Some(sub) => collect_binding_names(sub, out),
                    None => out.push(field.name.name.as_str().to_string()),
                }
            }
        }
        HirPatKind::Wildcard
        | HirPatKind::Literal(_)
        | HirPatKind::Range { .. }
        | HirPatKind::Rest => {}
    }
}

/// The type of the values a value of `ty` hands a callback: an `Option`'s or a
/// `Result`'s success payload, a sequence's element. `None` for anything else.
fn lent_value_ty(tcx: &TyCtxt, ty: Ty) -> Option<Ty> {
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    match tcx.kind_of(ty) {
        TyKind::Adt { def, substs } if def.local == u32::MAX || def.local == u32::MAX - 1 => {
            substs.types().first().copied()
        }
        TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. } => Some(*elem),
        _ => None,
    }
}

/// A closure's body as the walk reads it: a lifted function's block, or an
/// inline closure's expression.
enum ClosureBody<'a> {
    Block(&'a HirBlock),
    Expr(&'a HirExpr),
}

/// Whether a value of `ty` hands its own values to a callback its methods
/// call: an `Option`, a `Result`, a sequence, or a map.
fn lends_to_callback(tcx: &TyCtxt, ty: Ty) -> bool {
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    match tcx.kind_of(ty) {
        TyKind::Adt { def, .. } => def.local == u32::MAX || def.local == u32::MAX - 1,
        TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Array { .. } | TyKind::HashMap { .. } => true,
        _ => false,
    }
}

struct ShareScan<'a> {
    tcx: &'a TyCtxt,
    /// The parameter's name, plus every binding taken from a projection of it:
    /// `let row = grid[i]` names the parameter's own element, so a use of
    /// `row` reaches the parameter's storage exactly as `grid[i]` does.
    names: Vec<String>,
    escaped: bool,
    /// Whether this function's return type can carry the parameter's storage:
    /// a scalar or a `String` answer cannot, anything else can. It decides
    /// what a mention in a returned expression means, and nothing else - a
    /// mention elsewhere in the body is judged by the same read-only place
    /// rule whatever the function answers.
    ret_carries: bool,
    /// `(callee, parameter index)` for every use that is the whole argument
    /// of a direct call. Reading the parameter through a callee that only
    /// reads its own is still only reading, so the use is answered by that
    /// callee's summary rather than by giving up here - which is what lets a
    /// helper hand its collection to another helper without the caller
    /// copying it first.
    forwards: Vec<Forward<'a>>,
    /// Type parameters the walk read as copies. A generic body is summarised
    /// once for all its instantiations, and a value typed by one of these is a
    /// copy exactly in the instantiations that choose a copy type for it, so
    /// the answer holds for those.
    copy_params: Vec<ParamIdx>,
    /// Lifted closure bodies by name, so a closure capturing the parameter is
    /// judged by what its own body does with the capture.
    lifted: &'a HashMap<&'a str, &'a HirFn>,
    /// The function the walk reads, which every forward it records names.
    owner: &'a HirFn,
    /// Whether a mention that reaches the function's answer is recorded in
    /// `carried` rather than as an escape.
    carry: bool,
    /// Whether the walked storage reaches the function's answer.
    carried: bool,
    /// A call whose answer the walk follows in place of a name.
    tracked_expr: Option<HirId>,
    /// The names the walk started from, which a settling pass starts from
    /// again.
    initial_names: Vec<String>,
    /// Mutable locals the body only ever reassigns whole: never written
    /// through, mutated by a method, lent `&mut`, or captured.
    reassigned_only: HashSet<String>,
    /// Reassigned-only locals tracked from their declaration, because some
    /// assignment hands them a value reaching the storage.
    rebound: HashSet<String>,
    /// Reassigned-only locals found this pass to need tracking from their
    /// declaration.
    needs_rebound: HashSet<String>,
    /// Fresh vectors the body only pushes onto and reads: a value pushed onto
    /// one is held by it, so one handed the storage is tracked like a
    /// reassigned-only local.
    accumulators: HashSet<String>,
}

impl<'a> ShareScan<'a> {
    fn new(
        tcx: &'a TyCtxt,
        lifted: &'a HashMap<&'a str, &'a HirFn>,
        owner: &'a HirFn,
        names: Vec<String>,
        carry: bool,
    ) -> Self {
        let names_copy = names.clone();
        Self {
            tcx,
            names,
            escaped: false,
            ret_carries: carry,
            forwards: Vec::new(),
            copy_params: Vec::new(),
            lifted,
            owner,
            carry,
            carried: false,
            tracked_expr: None,
            initial_names: names_copy,
            reassigned_only: HashSet::new(),
            rebound: HashSet::new(),
            needs_rebound: HashSet::new(),
            accumulators: HashSet::new(),
        }
    }

    /// Runs `walk` until the reassigned-only locals it tracks settle: a local
    /// a later assignment hands the storage is tracked from its declaration,
    /// since a loop reaches its earlier uses after the assignment.
    fn settle(&mut self, walk: impl Fn(&mut Self)) {
        loop {
            walk(self);
            if self.needs_rebound.is_subset(&self.rebound) {
                return;
            }
            let found: Vec<String> = self.needs_rebound.drain().collect();
            self.rebound.extend(found);
            self.names = self.initial_names.clone();
            self.escaped = false;
            self.carried = false;
            self.forwards.clear();
            self.copy_params.clear();
            self.reassigned_only.clear();
            self.accumulators.clear();
        }
    }

    /// A use that hands the walked storage to the function's answer.
    fn reach_answer(&mut self) {
        if self.carry {
            self.carried = true;
        } else {
            self.escaped = true;
        }
    }

    /// Whether `e` builds a holder of the values it is given (a struct
    /// literal, `Some`, `Ok`, `Err`), and those values.
    fn holder_values(e: &HirExpr) -> Option<Vec<&HirExpr>> {
        let HirExprKind::Call { callee, args } = &e.kind else {
            return None;
        };
        let HirExprKind::Path { segments, .. } = &callee.kind else {
            return None;
        };
        match segments.as_slice() {
            [only] if only.name == "__struct" => Some(args.iter().skip(2).step_by(2).collect()),
            [only] if matches!(only.name.as_str(), "Some" | "Ok" | "Err") => {
                Some(args.iter().collect())
            }
            _ => None,
        }
    }

    /// Whether a value of `ty` is a copy, reading a type parameter as one and
    /// recording it as a condition of the answer.
    fn copy(&mut self, ty: Ty) -> bool {
        if let TyKind::Param { idx, .. } = self.tcx.kind_of(ty) {
            if !self.copy_params.contains(idx) {
                self.copy_params.push(*idx);
            }
            return true;
        }
        is_copy_ty(self.tcx, ty)
    }

    /// Whether a value of `ty` reaches none of the parameter's storage that a
    /// write could change: a copy, a string, which is never written in place,
    /// or a value with nowhere to hold a container.
    fn shares_nothing(&mut self, ty: Ty) -> bool {
        matches!(self.tcx.kind_of(ty), TyKind::String)
            || self.copy(ty)
            || cannot_carry(self.tcx, ty)
            || is_shared_handle(self.tcx, ty)
    }

    /// Whether `receiver.method(..)` answers elements copied out of the
    /// receiver into storage of their own, sharing nothing with it: a copy of
    /// a sequence whose elements are scalars or strings, or one such element
    /// through `next`, the walk a `for` loop over a sequence drives.
    fn answers_fresh_copy(&mut self, receiver: &HirExpr, method: &str) -> bool {
        if !FRESH_COPY_METHODS.contains(&method) && method != "next" {
            return false;
        }
        let elem = match self.tcx.kind_of(receiver.ty) {
            TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. } => *elem,
            _ => return false,
        };
        matches!(self.tcx.kind_of(elem), TyKind::String) || self.copy(elem)
    }

    /// Whether `let pattern = init` binds a closure capturing the parameter
    /// that keeps the parameter read-only: the binding is only ever called,
    /// so the closure never outlives this body, and the closure's own body
    /// only reads the capture. Forwards the closure body makes join this
    /// walk's, since they name the same storage.
    fn local_closure_only_reads(
        &mut self,
        pattern: &HirPat,
        init: &HirExpr,
        rest: &[HirStmt],
        tail: Option<&HirExpr>,
    ) -> bool {
        if !matches!(
            init.kind,
            HirExprKind::LiftedClosure { .. } | HirExprKind::Closure { .. }
        ) || !self.mentions_tracked(init)
        {
            return false;
        }
        let gossamer_hir::HirPatKind::Binding {
            name: binding,
            mutable: false,
        } = &pattern.kind
        else {
            return false;
        };
        let binding = binding.name.as_str();
        let only_called = rest.iter().all(|s| match &s.kind {
            HirStmtKind::Let { init, .. } => init.as_ref().is_none_or(|e| only_called(binding, e)),
            HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => only_called(binding, expr),
            HirStmtKind::Item(_) => true,
        }) && tail.is_none_or(|e| only_called(binding, e));
        if !only_called {
            return false;
        }
        if self.closure_reach(init, false, false).is_none() {
            self.escaped = true;
        }
        true
    }

    /// Where the closure `closure` takes the walked storage while it runs:
    /// `None` when it keeps it, otherwise whether its answer reaches it. The
    /// closure reaches the storage through the tracked names it captures, and
    /// through its own parameters when `lent` says it is handed the storage's
    /// values. `carry` says an answer reaching the storage is followed rather
    /// than kept. Forwards its body makes join this walk's.
    fn closure_reach(&mut self, closure: &HirExpr, lent: bool, carry: bool) -> Option<bool> {
        let (owner, mut names, body, params, ret_carries) = match &closure.kind {
            HirExprKind::LiftedClosure { name, captures } => {
                let lifted = self.lifted.get(name.name.as_str()).copied()?;
                let names: Vec<String> = captures
                    .iter()
                    .filter_map(|c| match &c.kind {
                        HirExprKind::Path { segments, .. } if self.is_tracked(segments) => {
                            segments.first().map(|s| s.name.as_str().to_string())
                        }
                        _ => None,
                    })
                    .collect();
                let body = &lifted.body.as_ref()?.block;
                // The first parameter of a capturing closure is its
                // environment, which the body reads through the capture
                // bindings instead.
                let params = lifted.params.get(usize::from(!captures.is_empty())..)?;
                let ret_carries = answer_carries(self.tcx, lifted);
                (lifted, names, ClosureBody::Block(body), params, ret_carries)
            }
            HirExprKind::Closure { params, body, .. } => {
                // An inline body names the tracked bindings themselves, except
                // where a parameter shadows one.
                let mut shadowed = Vec::new();
                for p in params {
                    collect_binding_names(&p.pattern, &mut shadowed);
                }
                let names: Vec<String> = self
                    .names
                    .iter()
                    .filter(|n| !shadowed.contains(n))
                    .cloned()
                    .collect();
                let ret_carries = !cannot_carry(self.tcx, body.ty);
                (
                    self.owner,
                    names,
                    ClosureBody::Expr(body),
                    params.as_slice(),
                    ret_carries,
                )
            }
            _ => return Some(false),
        };
        if lent {
            for p in params {
                collect_binding_names(&p.pattern, &mut names);
            }
        }
        if names.is_empty() {
            return Some(false);
        }
        let mut scan = ShareScan::new(self.tcx, self.lifted, owner, names, carry);
        scan.ret_carries = ret_carries;
        match body {
            ClosureBody::Block(block) => scan.settle(|scan| scan.block(block, false, ret_carries)),
            ClosureBody::Expr(expr) => scan.settle(|scan| scan.expr(expr, false, ret_carries)),
        }
        if scan.escaped || !scan.copy_params.is_empty() {
            return None;
        }
        self.forwards
            .extend(scan.forwards.into_iter().map(|f| Forward {
                in_closure: true,
                ..f
            }));
        Some(scan.carried)
    }

    /// Whether the value of `e` may reach the walked storage by a path the
    /// forwards do not already follow: a projection of a tracked name, a
    /// method's answer over one, a closure capturing one, a holder of one, or
    /// a branch answering one. A call handing the storage to a function is a
    /// forward, whose answer that function's summary describes.
    fn may_alias(&self, e: &HirExpr) -> bool {
        if self.tracked_expr == Some(e.id) {
            return true;
        }
        // A value with nowhere to hold a container (a string, or a scalar)
        // is a copy, whatever it was read out of.
        if matches!(self.tcx.kind_of(e.ty), TyKind::String) || cannot_carry(self.tcx, e.ty) {
            return false;
        }
        match &e.kind {
            HirExprKind::Path { segments, .. } => self.is_tracked(segments),
            HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                self.may_alias(receiver)
            }
            HirExprKind::Index { base, .. } => self.may_alias(base),
            // `st.bytes.slice(a, b)` answers storage of its own, and a shared
            // handle's method answers nothing of the parameter's storage.
            HirExprKind::MethodCall { receiver, name, .. }
                if fresh_copy_of(self.tcx, receiver.ty, &name.name)
                    || is_shared_handle(self.tcx, receiver.ty) =>
            {
                false
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                self.may_alias(receiver)
                    || args.iter().any(|a| {
                        matches!(
                            a.kind,
                            HirExprKind::Closure { .. } | HirExprKind::LiftedClosure { .. }
                        ) && self.mentions_tracked(a)
                    })
            }
            HirExprKind::Closure { .. } | HirExprKind::LiftedClosure { .. } => {
                self.mentions_tracked(e)
            }
            HirExprKind::Call { .. } => Self::holder_values(e)
                .is_some_and(|values| values.iter().any(|v| self.may_alias(v))),
            HirExprKind::Tuple(items) => items.iter().any(|i| self.may_alias(i)),
            HirExprKind::If {
                then_branch,
                else_branch,
                ..
            } => {
                self.may_alias(then_branch)
                    || else_branch.as_ref().is_some_and(|b| self.may_alias(b))
            }
            HirExprKind::Match { scrutinee, arms } => {
                self.may_alias(scrutinee) || arms.iter().any(|arm| self.may_alias(&arm.body))
            }
            HirExprKind::Block(b) => b.tail.as_ref().is_some_and(|t| self.may_alias(t)),
            _ => false,
        }
    }

    /// Whether `e` names a tracked binding anywhere inside it, a closure's
    /// captures included.
    fn mentions_tracked(&self, e: &HirExpr) -> bool {
        if self.tracked_expr == Some(e.id) {
            return true;
        }
        if let HirExprKind::Path { segments, .. } = &e.kind {
            return self.is_tracked(segments);
        }
        let mut found = false;
        gossamer_hir::for_each_child_expr(e, &mut |child| {
            found = found || self.mentions_tracked(child);
        });
        found
    }

    fn block(&mut self, b: &HirBlock, place: bool, returned: bool) {
        self.stmts_then_tail(&b.stmts, b.tail.as_deref(), place, returned);
    }

    fn stmts_then_tail(
        &mut self,
        stmts: &[HirStmt],
        tail: Option<&HirExpr>,
        place: bool,
        returned: bool,
    ) {
        for (at, s) in stmts.iter().enumerate() {
            match &s.kind {
                HirStmtKind::Let { pattern, init, .. } => {
                    if let Some(e) = init
                        && self.local_closure_only_reads(pattern, e, &stmts[at + 1..], tail)
                    {
                        continue;
                    }
                    // A holder built around the walked storage and bound by a
                    // name nothing writes reaches that storage through the
                    // name, so the name joins the tracked set and its uses are
                    // judged as uses of the storage.
                    if let Some(e) = init
                        && let gossamer_hir::HirPatKind::Binding {
                            name,
                            mutable: false,
                        } = &pattern.kind
                        && let Some(values) = Self::holder_values(e)
                        && values
                            .iter()
                            .any(|v| self.projection_of_tracked(v) && !self.shares_nothing(v.ty))
                    {
                        for v in values {
                            if self.projection_of_tracked(v) && !self.shares_nothing(v.ty) {
                                self.walk_projection_indices(v);
                            } else {
                                self.expr(v, false, false);
                            }
                        }
                        self.names.push(name.name.as_str().to_string());
                        continue;
                    }
                    if let Some(e) = init {
                        // A binding taken straight out of the parameter names
                        // the same storage, so it joins the tracked set rather
                        // than counting as a use: the walk then judges what the
                        // body does with it. A scalar element is the exception
                        // - `let byte = buf[i]` binds a copy of the byte, which
                        // reaches none of the parameter's storage - so it is
                        // walked as the read it is.
                        if let gossamer_hir::HirPatKind::Binding {
                            name,
                            mutable: false,
                        } = &pattern.kind
                            && self.projection_of_tracked(e)
                            && !self.shares_nothing(e.ty)
                        {
                            self.walk_projection_indices(e);
                            self.names.push(name.name.as_str().to_string());
                            continue;
                        }
                        // A mutable binding of a table read out of the storage
                        // takes a table of its own on every tier, so reading
                        // the table is the only use of the storage it makes.
                        if let gossamer_hir::HirPatKind::Binding { mutable: true, .. } =
                            &pattern.kind
                            && matches!(self.tcx.kind_of(e.ty), TyKind::HashMap { .. })
                            && self.projection_of_tracked(e)
                        {
                            self.walk_projection_indices(e);
                            continue;
                        }
                        // A fresh vector the body only pushes onto and reads
                        // holds what it is handed, so one handed the storage
                        // is tracked from here.
                        if let gossamer_hir::HirPatKind::Binding {
                            name,
                            mutable: true,
                        } = &pattern.kind
                            && is_fresh_vec(e)
                            && accumulates_only(
                                self.tcx,
                                name.name.as_str(),
                                &stmts[at + 1..],
                                tail,
                            )
                        {
                            let name = name.name.as_str().to_string();
                            self.accumulators.insert(name.clone());
                            if self.rebound.contains(&name) {
                                self.names.push(name);
                            }
                            continue;
                        }
                        // A mutable local the body only reassigns whole holds
                        // whatever it is handed without writing it, so one
                        // handed the storage joins the tracked names.
                        if let gossamer_hir::HirPatKind::Binding {
                            name,
                            mutable: true,
                        } = &pattern.kind
                            && !self.shares_nothing(e.ty)
                            && !cannot_carry(self.tcx, e.ty)
                            && reassigned_only(self.tcx, name.name.as_str(), &stmts[at + 1..], tail)
                        {
                            let name = name.name.as_str().to_string();
                            self.reassigned_only.insert(name.clone());
                            if self.rebound.contains(&name) || self.may_alias(e) {
                                self.expr(e, true, false);
                                self.names.push(name);
                                continue;
                            }
                        }
                        // An immutable binding of any other value that may
                        // reach the walked storage names that storage as well:
                        // the value is read where it sits, and the bindings
                        // join the tracked names, so what the body does with
                        // them is judged as a use of the storage.
                        if !self.shares_nothing(e.ty)
                            && !cannot_carry(self.tcx, e.ty)
                            && binds_immutably(pattern)
                            && self.may_alias(e)
                        {
                            self.expr(e, true, false);
                            self.track_pattern_bindings(pattern);
                            continue;
                        }
                        self.expr(e, false, false);
                    }
                }
                HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => {
                    self.expr(expr, false, false);
                }
                HirStmtKind::Item(_) => {}
            }
        }
        if let Some(t) = tail {
            // A tail expression is the returned value.
            self.expr(t, place, returned);
        }
    }

    /// Walks `e`. `place` says the value sits where reading the parameter
    /// keeps its storage inside the call; `returned` says the value leaves the
    /// call as the answer, where a read of the parameter's storage hands that
    /// storage to the caller and so is an escape however it was projected.
    fn expr(&mut self, e: &HirExpr, place: bool, returned: bool) {
        if self.escaped {
            return;
        }
        // The followed answer is judged where it sits, as a mention of a
        // tracked name is; its own arguments are not the storage followed.
        if self.tracked_expr == Some(e.id) {
            if !self.shares_nothing(e.ty) {
                if returned {
                    self.reach_answer();
                } else if !place {
                    self.escaped = true;
                }
            }
            return;
        }
        // A field or element read off the parameter yields something that
        // still reaches its storage whenever the read's own type can hold a
        // reference, so it is judged where it sits - exactly as a bare mention
        // is. A scalar read is a copy and falls through to the walk below.
        if !matches!(e.kind, HirExprKind::Path { .. })
            && self.projection_of_tracked(e)
            && !self.shares_nothing(e.ty)
        {
            if returned {
                self.reach_answer();
                return;
            }
            if !place {
                self.escaped = true;
                return;
            }
            self.walk_projection_indices(e);
            return;
        }
        match &e.kind {
            HirExprKind::Path { segments, .. } => {
                // A copy holds none of the parameter's storage, whatever
                // binding it was read through, and neither does a value with
                // nowhere to hold a container.
                if self.is_tracked(segments)
                    && !self.shares_nothing(e.ty)
                    && !cannot_carry(self.tcx, e.ty)
                {
                    if returned {
                        self.reach_answer();
                    } else if !place {
                        self.escaped = true;
                    }
                }
            }
            // Reading through the parameter keeps its storage inside the call.
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } if name.name == "push"
                && args.len() == 1
                && matches!(&receiver.kind, HirExprKind::Path { segments, .. }
                    if matches!(segments.as_slice(), [only] if self.accumulators.contains(only.name.as_str()))) =>
            {
                // The pushed value is held by the accumulator, which a value
                // reaching the storage makes tracked from its declaration.
                if let HirExprKind::Path { segments, .. } = &receiver.kind
                    && let [only] = segments.as_slice()
                    && !self.is_tracked(segments)
                    && self.may_alias(&args[0])
                {
                    self.needs_rebound.insert(only.name.as_str().to_string());
                }
                self.expr(&args[0], true, false);
            }
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                // A method answering a value with nowhere to hold a container
                // (a scalar, a string, or an `Option` or tuple of those)
                // answers a copy, so the receiver's storage stays inside the
                // call however the answer is used. Any other answer may reach
                // that storage - a cursor over it, a view of it - and is
                // read-only only where the whole call already sits in a
                // read-only place. This is the rule the field projection below
                // follows, for the same reason. A method answering fresh
                // storage copied out of a sequence of scalars or strings
                // answers nothing that reaches the receiver.
                let scalar = self.shares_nothing(e.ty)
                    || cannot_carry(self.tcx, e.ty)
                    || self.answers_fresh_copy(receiver, &name.name);
                let calls_back = CALLING_METHODS.contains(&name.name.as_str())
                    && lends_to_callback(self.tcx, receiver.ty);
                // The callback is handed the receiver's own values, so it
                // reaches the storage whenever the receiver does.
                let lends = calls_back && self.may_alias(receiver);
                self.expr(receiver, place || scalar, returned && !scalar);
                // A method that only reads the argument it is handed leaves
                // the argument's storage inside the call, exactly as a field
                // read does, so a parameter passed to one is still only read.
                let reads_args = READ_ONLY_ARG_METHODS.contains(&name.name.as_str());
                let mut answer_reaches = false;
                for a in args {
                    if calls_back
                        && matches!(
                            a.kind,
                            HirExprKind::LiftedClosure { .. } | HirExprKind::Closure { .. }
                        )
                    {
                        match self.closure_reach(a, lends, true) {
                            Some(carried) => answer_reaches |= carried,
                            None => self.escaped = true,
                        }
                        continue;
                    }
                    // A function named as the callback is handed the
                    // receiver's values as its first argument, which reach
                    // the storage unless they are copies.
                    if lends
                        && lent_value_ty(self.tcx, receiver.ty)
                            .is_none_or(|t| !self.shares_nothing(t))
                        && let HirExprKind::Path { def: Some(def), .. } = &a.kind
                        && matches!(
                            self.tcx.kind_of(a.ty),
                            TyKind::FnDef { .. } | TyKind::FnPtr(_)
                        )
                    {
                        self.forwards.push(Forward {
                            callee: Callee::Named(*def),
                            position: 0,
                            call: e.id,
                            owner: self.owner,
                            in_closure: false,
                        });
                        continue;
                    }
                    self.expr(a, reads_args, false);
                }
                // A callback answering the storage hands it to the method's
                // answer, which is then judged where it sits.
                if answer_reaches && !scalar {
                    if returned {
                        self.reach_answer();
                    } else if !place {
                        self.escaped = true;
                    }
                }
            }
            HirExprKind::Index { base, index } => {
                let scalar = self.shares_nothing(e.ty);
                self.expr(base, true, returned && !scalar);
                self.expr(index, false, false);
            }
            // A goroutine runs inside the `cohort` its `spawn` sits in (the
            // checker holds every spawn to one in its own function), and the
            // cohort joins it on every exit, so a closure that only reads the
            // storage, and answers nothing that reaches it, hands it nowhere
            // that outlives this call.
            HirExprKind::Call { callee, args }
                if is_spawn(callee)
                    && args.iter().any(|a| {
                        matches!(
                            a.kind,
                            HirExprKind::LiftedClosure { .. } | HirExprKind::Closure { .. }
                        )
                    }) =>
            {
                for a in args {
                    if matches!(
                        a.kind,
                        HirExprKind::LiftedClosure { .. } | HirExprKind::Closure { .. }
                    ) {
                        if self.closure_reach(a, false, false) != Some(false) {
                            self.escaped = true;
                        }
                    } else {
                        self.any_mention(a);
                    }
                }
            }
            HirExprKind::Call { callee, args } => {
                // A holder answered by the function carries what it holds into
                // the answer; anywhere else it keeps it.
                if let Some(values) = Self::holder_values(e) {
                    for v in values {
                        self.expr(v, false, returned);
                    }
                    return;
                }
                self.expr(callee, false, false);
                let target = match &callee.kind {
                    HirExprKind::Path { def: Some(d), .. } => Some(Callee::Named(*d)),
                    _ => value_signature(self.tcx, self.owner, callee).map(Callee::Value),
                };
                // A standard-library function that keeps no state and answers
                // a value unable to hold its argument can only read it.
                let std_reads = std_call_reads_args(self.tcx, callee, e.ty);
                for (idx, a) in args.iter().enumerate() {
                    // `crc32::update_window(crc, st.bytes, ..)` reads the
                    // parameter or a field of it and keeps nothing.
                    if std_reads
                        && (matches!(&a.kind, HirExprKind::Path { segments, .. } if self.is_tracked(segments))
                            || self.projection_of_tracked(a))
                    {
                        continue;
                    }
                    // An argument that is the parameter's name, or a field or
                    // element of it, is a forward: the callee's parameter then
                    // names storage inside this one, and whether it stays
                    // inside the call is the callee's own answer for that
                    // position.
                    if let Some(target) = target
                        && self.projection_of_tracked(a)
                        && !self.shares_nothing(a.ty)
                    {
                        self.walk_projection_indices(a);
                        self.forwards.push(Forward {
                            callee: target,
                            position: idx,
                            call: e.id,
                            owner: self.owner,
                            in_closure: false,
                        });
                        continue;
                    }
                    // Any other argument that may reach the storage - a
                    // lookup in it, an entry of it - is read where it sits
                    // and handed on the same way.
                    if let Some(target) = target
                        && !self.shares_nothing(a.ty)
                        && !cannot_carry(self.tcx, a.ty)
                        && self.may_alias(a)
                    {
                        self.expr(a, true, false);
                        self.forwards.push(Forward {
                            callee: target,
                            position: idx,
                            call: e.id,
                            owner: self.owner,
                            in_closure: false,
                        });
                        continue;
                    }
                    self.expr(a, false, false);
                }
            }
            HirExprKind::Assign { place: lhs, value } => {
                // A reassigned-only local takes the value whole, so a value
                // reaching the storage is held by a tracked name.
                if let HirExprKind::Path { segments, .. } = &lhs.kind
                    && let [only] = segments.as_slice()
                    && self.reassigned_only.contains(only.name.as_str())
                {
                    if self.is_tracked(segments) {
                        self.expr(value, true, false);
                        return;
                    }
                    if self.may_alias(value) {
                        self.needs_rebound.insert(only.name.as_str().to_string());
                        self.expr(value, true, false);
                        return;
                    }
                }
                self.expr(lhs, false, false);
                self.expr(value, false, false);
            }
            HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                // A scalar read out of the parameter is a copy, so the storage
                // stays inside the call however the value is used. Any other
                // field type yields something that still reaches the
                // parameter's storage, and is read-only only where the whole
                // projection already sits in a read-only place.
                let scalar = self.shares_nothing(e.ty);
                self.expr(receiver, place || scalar, returned && !scalar);
            }
            HirExprKind::Unary { operand, .. } => self.expr(operand, false, false),
            HirExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs, false, false);
                self.expr(rhs, false, false);
            }
            HirExprKind::Cast { value, .. } => self.expr(value, false, false),
            HirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expr(condition, false, false);
                self.expr(then_branch, place, returned);
                if let Some(e) = else_branch {
                    self.expr(e, place, returned);
                }
            }
            HirExprKind::Match { scrutinee, arms } => {
                // `for x in grid[i]` walks the parameter's own elements: the
                // loop binding names storage inside the parameter exactly as
                // `let row = grid[i]` does, so it joins the tracked names.
                let walked = self.walked_elements(scrutinee);
                // A match on the parameter, or on a field or element of it,
                // binds names inside the parameter's storage, which join the
                // tracked names the way `let` bindings of it do.
                let destructured = !walked
                    && self.projection_of_tracked(scrutinee)
                    && !self.shares_nothing(scrutinee.ty);
                // Any other scrutinee that may reach the storage - a lookup in
                // it, a call handed it - is only taken apart into the arms'
                // bindings, which are then tracked the same way.
                let aliased = !walked
                    && !destructured
                    && !self.shares_nothing(scrutinee.ty)
                    && !cannot_carry(self.tcx, scrutinee.ty)
                    && self.may_alias(scrutinee);
                if walked {
                    if let HirExprKind::MethodCall { receiver, .. } = &scrutinee.kind {
                        self.walk_projection_indices(receiver);
                    }
                } else if destructured {
                    self.walk_projection_indices(scrutinee);
                } else if aliased {
                    self.expr(scrutinee, true, false);
                } else {
                    self.expr(scrutinee, false, false);
                }
                for arm in arms {
                    // An arm's bindings name storage only inside that arm.
                    let outer_names = self.names.len();
                    if walked {
                        self.track_some_binding(&arm.pattern);
                    } else if destructured || aliased {
                        self.track_pattern_bindings(&arm.pattern);
                    }
                    if let Some(g) = &arm.guard {
                        self.expr(g, false, false);
                    }
                    self.expr(&arm.body, place, returned);
                    self.names.truncate(outer_names);
                }
            }
            HirExprKind::Loop { body, .. } => self.expr(body, false, false),
            HirExprKind::While {
                condition, body, ..
            } => {
                self.expr(condition, false, false);
                self.expr(body, false, false);
            }
            HirExprKind::Block(b) => self.block(b, place, returned),
            HirExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.expr(s, false, false);
                }
                if let Some(t) = end {
                    self.expr(t, false, false);
                }
            }
            // A tuple holds its items wherever it sits itself.
            HirExprKind::Tuple(items) => {
                for i in items {
                    self.expr(i, place, returned);
                }
            }
            // So does an array or `Vec` literal; a repeat's count is an
            // integer, a read wherever it sits.
            HirExprKind::Array(gossamer_hir::HirArrayExpr::List(items)) => {
                for i in items {
                    self.expr(i, place, returned);
                }
            }
            HirExprKind::Array(gossamer_hir::HirArrayExpr::Repeat { value, count }) => {
                self.expr(value, place, returned);
                self.expr(count, true, false);
            }
            // An early exit answers the function wherever the answer's type
            // can hold the parameter.
            HirExprKind::Return(Some(e)) => self.expr(e, false, self.ret_carries),
            // A loop's break value goes wherever the loop's value goes, which
            // this walk does not follow.
            HirExprKind::Break { value: Some(e), .. } => self.expr(e, false, false),
            // Everything not named above may carry the value somewhere this
            // walk does not model, so any mention inside it is an escape.
            _ => self.any_mention(e),
        }
    }

    /// Whether the name is mentioned anywhere in a subtree this walk does not
    /// model precisely - a closure body it was lifted into, a `select` arm.
    /// The whole subtree counts, not just its root: a capture list or an arm
    /// body reaches the name several nodes down.
    fn any_mention(&mut self, e: &HirExpr) {
        if self.escaped {
            return;
        }
        if let HirExprKind::Path { segments, .. } = &e.kind
            && self.is_tracked(segments)
        {
            self.escaped = true;
            return;
        }
        gossamer_hir::for_each_child_expr(e, &mut |child| self.any_mention(child));
    }

    /// Whether `scrutinee` is `seq.next()` over a sequence the parameter
    /// holds whose elements are not copies: the element walk a `for` loop
    /// drives, handing the body the parameter's own elements.
    fn walked_elements(&mut self, scrutinee: &HirExpr) -> bool {
        let HirExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } = &scrutinee.kind
        else {
            return false;
        };
        if name.name != "next" || !args.is_empty() || !self.projection_of_tracked(receiver) {
            return false;
        }
        let elem = match self.tcx.kind_of(receiver.ty) {
            TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. } => *elem,
            _ => return false,
        };
        !self.copy(elem)
    }

    /// Tracks the names a `Some(pattern)` arm binds out of a walked element.
    fn track_some_binding(&mut self, pattern: &gossamer_hir::HirPat) {
        use gossamer_hir::HirPatKind;
        match &pattern.kind {
            HirPatKind::Variant { fields, .. } => match fields.as_slice() {
                [] => {}
                [
                    HirPat {
                        kind:
                            HirPatKind::Binding {
                                name,
                                mutable: false,
                            },
                        ..
                    },
                ] => self.names.push(name.name.as_str().to_string()),
                [field] => self.track_pattern_bindings(field),
                _ => self.escaped = true,
            },
            HirPatKind::Wildcard => {}
            _ => self.escaped = true,
        }
    }

    /// Tracks every name `pattern` binds out of a tracked value. A `mut`
    /// binding takes a value of its own, which this walk does not follow, so
    /// it counts as a use that keeps the parameter.
    fn track_pattern_bindings(&mut self, pattern: &gossamer_hir::HirPat) {
        use gossamer_hir::HirPatKind;
        // A copy, or a string, read out of the parameter shares nothing a
        // write could reach.
        if self.shares_nothing(pattern.ty) {
            return;
        }
        match &pattern.kind {
            HirPatKind::Binding {
                name,
                mutable: false,
            } => self.names.push(name.name.as_str().to_string()),
            HirPatKind::At {
                name,
                mutable: false,
                sub,
            } => {
                self.names.push(name.name.as_str().to_string());
                self.track_pattern_bindings(sub);
            }
            HirPatKind::Binding { mutable: true, .. }
            | HirPatKind::At { mutable: true, .. }
            | HirPatKind::Ref { .. } => self.escaped = true,
            HirPatKind::Tuple(subs)
            | HirPatKind::Variant { fields: subs, .. }
            | HirPatKind::Or(subs) => {
                for sub in subs {
                    self.track_pattern_bindings(sub);
                }
            }
            HirPatKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                for sub in prefix.iter().chain(suffix) {
                    self.track_pattern_bindings(sub);
                }
                if let Some(rest) = rest {
                    self.track_pattern_bindings(rest);
                }
            }
            HirPatKind::Struct { fields, .. } => {
                for field in fields {
                    match &field.pattern {
                        Some(sub) => self.track_pattern_bindings(sub),
                        None => self.names.push(field.name.name.as_str().to_string()),
                    }
                }
            }
            HirPatKind::Wildcard
            | HirPatKind::Literal(_)
            | HirPatKind::Range { .. }
            | HirPatKind::Rest => {}
        }
    }

    /// Whether a one-segment path names the parameter or one of its aliases.
    fn is_tracked(&self, segments: &[gossamer_ast::Ident]) -> bool {
        segments.len() == 1
            && self
                .names
                .iter()
                .any(|tracked| tracked == segments[0].name.as_str())
    }

    /// Whether `e` is a chain of field / element reads rooted at a tracked
    /// name, so the value it yields lives inside the parameter's storage.
    fn projection_of_tracked(&self, e: &HirExpr) -> bool {
        if self.tracked_expr == Some(e.id) {
            return true;
        }
        match &e.kind {
            HirExprKind::Path { segments, .. } => self.is_tracked(segments),
            HirExprKind::Field { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. }
            | HirExprKind::Index { base: receiver, .. } => self.projection_of_tracked(receiver),
            _ => false,
        }
    }

    /// Walks the index expressions of a projection chain, which are ordinary
    /// uses of whatever they name.
    fn walk_projection_indices(&mut self, e: &HirExpr) {
        match &e.kind {
            HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                self.walk_projection_indices(receiver);
            }
            HirExprKind::Index { base, index } => {
                self.walk_projection_indices(base);
                self.expr(index, false, false);
            }
            _ => {}
        }
    }
}
