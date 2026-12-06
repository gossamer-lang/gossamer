//! Locks taken in opposite orders on two paths of a program.
//!
//! When one path holds lock `a` while it takes `b` and another holds `b`
//! while it takes `a`, two goroutines can each take their first lock and wait
//! forever for the second. Each function is summarized by the locks it takes
//! and the order it takes them in, written in terms of its parameters, so a
//! call `transfer(a, b)` and a call `transfer(b, a)` give the orders `a`
//! before `b` and `b` before `a`.
//!
//! A lock is named by its root (a parameter, a local binding, or a `static`)
//! and the field path below it. A parameter maps to a lock at a call site
//! only when the argument is a binding, or a field path below one; an
//! argument naming no place maps to no lock, so a reported cycle is one the
//! program spells. Calls through a method or a callable value are not
//! followed, and a closure body starts with no lock held, since it may run
//! after its creator releases them. The exceptions are the callbacks of
//! `MutexCell::update` / `with` and `RwLock::with_read` / `with_write`,
//! which run while that lock is held.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};

use gossamer_ast::visitor::{Visitor, walk_expr, walk_stmt};
use gossamer_ast::{
    Block, Expr, ExprKind, FieldSelector, FnDecl, FnParam, ImplItem, Item, ItemKind, ModBody,
    NodeId, PatternKind, SourceFile, Stmt, StmtKind,
};
use gossamer_lex::Span;
use gossamer_resolve::{DefId, Resolution, Resolutions};

use crate::context::TyCtxt;
use crate::table::TypeTable;
use crate::ty::TyKind;

/// The lint these findings belong to.
pub const LOCK_ORDER_LINT: &str = "lock_order";

/// Locks a program takes in an order that some other path reverses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockOrderCycle {
    /// Where the first order is taken.
    pub span: Span,
    /// The locks of the cycle, each taken while the one before it is held,
    /// and the first again while the last is held.
    pub locks: Vec<String>,
    /// Where each later step of the cycle is taken, with the pair it takes.
    pub others: Vec<(Span, String, String)>,
}

/// Every cycle of lock orders in `sf`.
#[must_use]
pub fn find_lock_order_cycles(
    sf: &SourceFile,
    resolutions: &Resolutions,
    table: &TypeTable,
    tcx: &TyCtxt,
) -> Vec<LockOrderCycle> {
    let mut fns: Vec<(Option<DefId>, &FnDecl)> = Vec::new();
    collect_fns(&sf.items, resolutions, &mut fns);
    let callable: HashMap<DefId, usize> = fns
        .iter()
        .enumerate()
        .filter_map(|(index, (def, _))| def.map(|def| (def, index)))
        .collect();
    let ctx = Ctx {
        resolutions,
        table,
        tcx,
        sf,
        callable,
    };
    let mut summaries = vec![Summary::default(); fns.len()];
    // Least fixpoint: a summary only grows, and every lock it names is a
    // root of the program's syntax with a field path written in it.
    loop {
        let mut changed = false;
        for (index, (_, decl)) in fns.iter().enumerate() {
            let next = summarize(&ctx, index, decl, &summaries);
            if next != summaries[index] {
                summaries[index] = next;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    cycles(&summaries)
}

fn collect_fns<'a>(
    items: &'a [Item],
    resolutions: &Resolutions,
    out: &mut Vec<(Option<DefId>, &'a FnDecl)>,
) {
    for item in items {
        match &item.kind {
            ItemKind::Fn(decl) if decl.body.is_some() => {
                out.push((resolutions.definition_of(item.id), decl));
            }
            ItemKind::Impl(decl) => {
                for impl_item in &decl.items {
                    if let ImplItem::Fn(decl) = impl_item
                        && decl.body.is_some()
                    {
                        out.push((None, decl));
                    }
                }
            }
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(items) = &decl.body {
                    collect_fns(items, resolutions, out);
                }
            }
            _ => {}
        }
    }
}

/// Where a lock lives.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Root {
    /// The function's parameter at this position.
    Param(usize),
    /// A local binding of the function at this index.
    Local(usize, NodeId),
    /// A `static`.
    Global(DefId),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Lock {
    root: Root,
    path: Vec<String>,
}

impl Lock {
    fn is_concrete(&self) -> bool {
        !matches!(self.root, Root::Param(_))
    }
}

/// What a function does with locks, in terms of its own parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Summary {
    /// Every lock it takes, directly or through a call, and where.
    acquires: BTreeMap<Lock, Span>,
    /// Every pair it takes in order: the second while the first is held.
    edges: BTreeMap<(Lock, Lock), Span>,
    /// How the source names each lock that is not a parameter.
    names: BTreeMap<Lock, String>,
}

struct Ctx<'a> {
    resolutions: &'a Resolutions,
    table: &'a TypeTable,
    tcx: &'a TyCtxt,
    sf: &'a SourceFile,
    callable: HashMap<DefId, usize>,
}

impl Ctx<'_> {
    fn type_name(&self, expr: &Expr) -> Option<&str> {
        let ty = self.table.get(expr.id)?;
        match self.tcx.kind(ty)? {
            TyKind::Adt { def, .. } => self.tcx.def_name(*def),
            _ => None,
        }
    }
}

/// One held lock. A guard's lock is released when its block ends; a bare
/// `m.lock()` holds until `m.unlock()`.
struct Held {
    lock: Lock,
    guard_depth: Option<usize>,
}

struct Walk<'c, 'a> {
    ctx: &'c Ctx<'a>,
    index: usize,
    summaries: &'c [Summary],
    params: HashMap<NodeId, usize>,
    guards: HashMap<NodeId, Lock>,
    held: Vec<Held>,
    depth: usize,
    out: Summary,
}

fn summarize(ctx: &Ctx<'_>, index: usize, decl: &FnDecl, summaries: &[Summary]) -> Summary {
    let mut params = HashMap::new();
    for (position, param) in decl.params.iter().enumerate() {
        if let FnParam::Typed { pattern, .. } = param
            && matches!(pattern.kind, PatternKind::Ident { .. })
        {
            params.insert(pattern.id, position);
        }
    }
    let mut walk = Walk {
        ctx,
        index,
        summaries,
        params,
        guards: HashMap::new(),
        held: Vec::new(),
        depth: 0,
        out: Summary::default(),
    };
    if let Some(body) = &decl.body {
        walk.visit_expr(body);
    }
    walk.out
}

impl Walk<'_, '_> {
    /// The lock `expr` names, with how the source writes it.
    fn lock_of(&self, expr: &Expr) -> Option<(Lock, String)> {
        match &expr.kind {
            ExprKind::Path(path) => {
                let root = match self.ctx.resolutions.get(expr.id)? {
                    Resolution::Local(id) => match self.params.get(&id) {
                        Some(position) => Root::Param(*position),
                        None => Root::Local(self.index, id),
                    },
                    Resolution::Def { def, .. } => Root::Global(def),
                    _ => return None,
                };
                let name = path.segments.last()?.name.name.clone();
                Some((
                    Lock {
                        root,
                        path: Vec::new(),
                    },
                    name,
                ))
            }
            ExprKind::FieldAccess { receiver, field } => {
                let (mut lock, text) = self.lock_of(receiver)?;
                let field = match field {
                    FieldSelector::Named(name) => name.name.clone(),
                    FieldSelector::Index(index) => index.to_string(),
                };
                let text = format!("{text}.{field}");
                lock.path.push(field);
                Some((lock, text))
            }
            _ => None,
        }
    }

    fn acquire(&mut self, lock: Lock, name: String, span: Span) {
        for held in &self.held {
            if held.lock != lock {
                self.out
                    .edges
                    .entry((held.lock.clone(), lock.clone()))
                    .or_insert(span);
            }
        }
        if lock.is_concrete() {
            self.out.names.entry(lock.clone()).or_insert(name);
        }
        self.out.acquires.entry(lock).or_insert(span);
    }

    fn release(&mut self, lock: &Lock) {
        if let Some(position) = self.held.iter().rposition(|held| &held.lock == lock) {
            self.held.remove(position);
        }
    }

    /// Takes the callee's locks and orders at the call `expr`, with each of
    /// its parameters read as the argument in that position.
    fn call(&mut self, expr: &Expr, callee: &Expr, args: &[Expr]) {
        if self.ctx.sf.named_args.contains_key(&expr.id) {
            return;
        }
        let Some(Resolution::Def { def, .. }) = self.ctx.resolutions.get(callee.id) else {
            return;
        };
        let Some(&target) = self.ctx.callable.get(&def) else {
            return;
        };
        let summary = &self.summaries[target];
        let arguments: Vec<Option<(Lock, String)>> =
            args.iter().map(|arg| self.lock_of(arg)).collect();
        let map = |lock: &Lock| -> Option<(Lock, String)> {
            match lock.root {
                Root::Param(position) => {
                    let (mut root, mut text) = arguments.get(position)?.clone()?;
                    for field in &lock.path {
                        text = format!("{text}.{field}");
                        root.path.push(field.clone());
                    }
                    Some((root, text))
                }
                _ => Some((lock.clone(), summary.names.get(lock)?.clone())),
            }
        };
        let acquired: Vec<(Lock, String)> = summary.acquires.keys().filter_map(map).collect();
        let edges: Vec<((Lock, String), (Lock, String))> = summary
            .edges
            .keys()
            .filter_map(|(from, to)| Some((map(from)?, map(to)?)))
            .collect();
        for (lock, name) in acquired {
            self.acquire(lock, name, expr.span);
        }
        for ((from, from_name), (to, to_name)) in edges {
            if from == to {
                continue;
            }
            for (lock, name) in [(&from, from_name), (&to, to_name)] {
                if lock.is_concrete() {
                    self.out.names.entry(lock.clone()).or_insert(name);
                }
            }
            self.out.edges.entry((from, to)).or_insert(expr.span);
        }
    }

    /// Walks a closure body with only `held` taken: the callback a lock runs
    /// while it holds that lock, or none for any other closure.
    fn closure(&mut self, body: &Expr, held: Vec<Held>) {
        let outer = std::mem::replace(&mut self.held, held);
        let depth = std::mem::replace(&mut self.depth, 0);
        self.visit_expr(body);
        self.held = outer;
        self.depth = depth;
    }

    /// The lock a callback runs under: a `MutexCell` during `update` /
    /// `with`, an `RwLock` during `with_read` / `with_write`.
    fn callback_lock(&self, receiver: &Expr, method: &str) -> Option<(Lock, String)> {
        let held_during = match self.ctx.type_name(receiver)? {
            "sync::MutexCell" => matches!(method, "update" | "with"),
            "sync::RwLock" => matches!(method, "with_read" | "with_write"),
            _ => false,
        };
        if held_during {
            self.lock_of(receiver)
        } else {
            None
        }
    }
}

impl Visitor for Walk<'_, '_> {
    fn visit_block(&mut self, block: &Block) {
        self.depth += 1;
        for stmt in &block.stmts {
            self.visit_stmt(stmt);
        }
        if let Some(tail) = &block.tail {
            self.visit_expr(tail);
        }
        let depth = self.depth;
        self.held.retain(|held| held.guard_depth != Some(depth));
        self.depth -= 1;
    }

    fn visit_stmt(&mut self, stmt: &Stmt) {
        walk_stmt(self, stmt);
        // `let g = m.lock()` turns the lock the call took into a guard held
        // to the end of this block; `let _ = m.lock()` releases it at once.
        if let StmtKind::Let {
            pattern,
            init: Some(init),
            ..
        } = &stmt.kind
            && let ExprKind::MethodCall { receiver, name, .. } = &init.kind
            && name.name == "lock"
            && self.ctx.type_name(receiver) == Some("sync::Mutex")
            && let Some((lock, _)) = self.lock_of(receiver)
        {
            self.release(&lock);
            if matches!(pattern.kind, PatternKind::Ident { .. }) {
                self.guards.insert(pattern.id, lock.clone());
                self.held.push(Held {
                    lock,
                    guard_depth: Some(self.depth),
                });
            }
        }
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                if let Some((lock, lock_name)) = self.callback_lock(receiver, &name.name) {
                    self.visit_expr(receiver);
                    self.acquire(lock.clone(), lock_name, expr.span);
                    for arg in args {
                        if let ExprKind::Closure { body, .. } = &arg.kind {
                            let mut held: Vec<Held> = self
                                .held
                                .iter()
                                .map(|held| Held {
                                    lock: held.lock.clone(),
                                    guard_depth: None,
                                })
                                .collect();
                            held.push(Held {
                                lock: lock.clone(),
                                guard_depth: None,
                            });
                            self.closure(body, held);
                        } else {
                            self.visit_expr(arg);
                        }
                    }
                    return;
                }
                walk_expr(self, expr);
                let is_mutex = self.ctx.type_name(receiver) == Some("sync::Mutex");
                match name.name.as_str() {
                    "lock" if is_mutex && args.is_empty() => {
                        if let Some((lock, lock_name)) = self.lock_of(receiver) {
                            self.acquire(lock.clone(), lock_name, expr.span);
                            self.held.push(Held {
                                lock,
                                guard_depth: None,
                            });
                        }
                    }
                    "unlock" => {
                        let guard = match self.ctx.resolutions.get(receiver.id) {
                            Some(Resolution::Local(id)) => self.guards.get(&id).cloned(),
                            _ => None,
                        };
                        let lock = guard.or_else(|| {
                            is_mutex
                                .then(|| self.lock_of(receiver).map(|(lock, _)| lock))
                                .flatten()
                        });
                        if let Some(lock) = lock {
                            self.release(&lock);
                        }
                    }
                    _ => {}
                }
            }
            ExprKind::Call { callee, args } => {
                walk_expr(self, expr);
                self.call(expr, callee, args);
            }
            ExprKind::Closure { body, .. } => self.closure(body, Vec::new()),
            _ => walk_expr(self, expr),
        }
    }
}

/// The cycles among the orders the program takes concrete locks in.
fn cycles(summaries: &[Summary]) -> Vec<LockOrderCycle> {
    let mut graph: BTreeMap<Lock, BTreeMap<Lock, Span>> = BTreeMap::new();
    let mut names: BTreeMap<Lock, String> = BTreeMap::new();
    for summary in summaries {
        for ((from, to), span) in &summary.edges {
            if from.is_concrete() && to.is_concrete() {
                graph
                    .entry(from.clone())
                    .or_default()
                    .entry(to.clone())
                    .or_insert(*span);
            }
        }
        for (lock, name) in &summary.names {
            names.entry(lock.clone()).or_insert_with(|| name.clone());
        }
    }
    let mut out = Vec::new();
    for component in strongly_connected(&graph) {
        let Some(path) = cycle_in(&graph, &component) else {
            continue;
        };
        let name = |lock: &Lock| {
            names
                .get(lock)
                .cloned()
                .unwrap_or_else(|| "a lock".to_string())
        };
        let steps: Vec<(Span, String, String)> = path
            .iter()
            .zip(path.iter().cycle().skip(1))
            .map(|(from, to)| (graph[from][to], name(from), name(to)))
            .collect();
        let Some((first, others)) = steps.split_first() else {
            continue;
        };
        out.push(LockOrderCycle {
            span: first.0,
            locks: path.iter().map(name).collect(),
            others: others.to_vec(),
        });
    }
    out.sort_by_key(|cycle| (cycle.span.file.as_u32(), cycle.span.start));
    out
}

/// The strongly connected components of `graph` with more than one lock.
fn strongly_connected(graph: &BTreeMap<Lock, BTreeMap<Lock, Span>>) -> Vec<Vec<Lock>> {
    struct Tarjan<'g> {
        graph: &'g BTreeMap<Lock, BTreeMap<Lock, Span>>,
        index: BTreeMap<Lock, usize>,
        low: BTreeMap<Lock, usize>,
        stack: Vec<Lock>,
        on_stack: std::collections::BTreeSet<Lock>,
        next: usize,
        out: Vec<Vec<Lock>>,
    }
    impl Tarjan<'_> {
        fn visit(&mut self, lock: &Lock) {
            self.index.insert(lock.clone(), self.next);
            self.low.insert(lock.clone(), self.next);
            self.next += 1;
            self.stack.push(lock.clone());
            self.on_stack.insert(lock.clone());
            let successors: Vec<Lock> = self
                .graph
                .get(lock)
                .map(|next| next.keys().cloned().collect())
                .unwrap_or_default();
            for next in successors {
                if !self.index.contains_key(&next) {
                    self.visit(&next);
                    let low = self.low[lock].min(self.low[&next]);
                    self.low.insert(lock.clone(), low);
                } else if self.on_stack.contains(&next) {
                    let low = self.low[lock].min(self.index[&next]);
                    self.low.insert(lock.clone(), low);
                }
            }
            if self.low[lock] == self.index[lock] {
                let mut component = Vec::new();
                while let Some(top) = self.stack.pop() {
                    self.on_stack.remove(&top);
                    let done = &top == lock;
                    component.push(top);
                    if done {
                        break;
                    }
                }
                if component.len() > 1 {
                    component.sort();
                    self.out.push(component);
                }
            }
        }
    }
    let mut tarjan = Tarjan {
        graph,
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: std::collections::BTreeSet::new(),
        next: 0,
        out: Vec::new(),
    };
    for lock in graph.keys() {
        if !tarjan.index.contains_key(lock) {
            tarjan.visit(lock);
        }
    }
    tarjan.out
}

/// The shortest cycle through the first lock of `component`, following
/// edges inside it.
fn cycle_in(graph: &BTreeMap<Lock, BTreeMap<Lock, Span>>, component: &[Lock]) -> Option<Vec<Lock>> {
    let start = component.first()?;
    let mut parent: BTreeMap<Lock, Lock> = BTreeMap::new();
    let mut queue = std::collections::VecDeque::from([start.clone()]);
    while let Some(lock) = queue.pop_front() {
        let Some(successors) = graph.get(&lock) else {
            continue;
        };
        for next in successors.keys().filter(|next| component.contains(next)) {
            if next == start {
                let mut path = vec![lock.clone()];
                while let Some(before) = parent.get(path.last()?) {
                    path.push(before.clone());
                }
                path.reverse();
                return Some(path);
            }
            if !parent.contains_key(next) {
                parent.insert(next.clone(), lock.clone());
                queue.push_back(next.clone());
            }
        }
    }
    None
}
