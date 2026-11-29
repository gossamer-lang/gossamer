//! Two ways to lock a `sync::MutexCell` that a single `update` replaces.
//!
//! `counter.set(counter.get() + 1)` takes the lock for the `get`, releases
//! it, and takes it again for the `set`, so a write another goroutine makes
//! in between is overwritten and lost. `counter.update(|n| n + 1)` holds the
//! lock across the read and the write. A `set` whose argument reads the same
//! handle, through `get` or `with`, is reported; the handle is the same when
//! both name one binding, or one field path below it.
//!
//! A `sync::Mutex` held around nothing but a cell's calls is reported too:
//! the cell takes its own lock on every call, so the `Mutex` only adds a
//! second lock that every goroutine must also take, in the same order, to
//! stay clear of a deadlock. One `update` does the whole change under the
//! cell's lock alone.

#![forbid(unsafe_code)]

use gossamer_ast::visitor::{Visitor, walk_block, walk_expr};
use gossamer_ast::{Block, Expr, ExprKind, FieldSelector, SourceFile, Stmt, StmtKind};
use gossamer_lex::Span;
use gossamer_resolve::Resolutions;

use crate::context::TyCtxt;
use crate::table::TypeTable;
use crate::ty::TyKind;

/// The lint these findings belong to.
pub const SPLIT_CELL_UPDATE_LINT: &str = "split_cell_update";

/// One `set` of a `sync::MutexCell` fed by a read of the same handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitCellUpdate {
    /// The `set` call.
    pub span: Span,
    /// The handle as written, `counter` or `self.hits`.
    pub handle: String,
    /// The read that feeds the write: `get` or `with`.
    pub read: String,
}

/// Every `set` in `sf` whose argument reads the same `sync::MutexCell` it writes.
#[must_use]
pub fn find_split_cell_updates(
    sf: &SourceFile,
    resolutions: &Resolutions,
    table: &TypeTable,
    tcx: &TyCtxt,
) -> Vec<SplitCellUpdate> {
    let mut finder = Finder {
        resolutions,
        table,
        tcx,
        out: Vec::new(),
    };
    finder.visit_source_file(sf);
    finder.out
}

struct Finder<'a> {
    resolutions: &'a Resolutions,
    table: &'a TypeTable,
    tcx: &'a TyCtxt,
    out: Vec<SplitCellUpdate>,
}

impl Finder<'_> {
    fn is_cell(&self, expr: &Expr) -> bool {
        self.table.get(expr.id).is_some_and(|ty| {
            matches!(self.tcx.kind(ty), Some(TyKind::Adt { def, .. })
                if self.tcx.def_name(*def) == Some("sync::MutexCell"))
        })
    }

    /// The identity of the handle `expr` names: its root binding's
    /// resolution and the field path below it, or `None` for an expression
    /// that names no place (a call, a literal).
    fn handle_key(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Path(_) => self
                .resolutions
                .get(expr.id)
                .map(|resolution| format!("{resolution:?}")),
            ExprKind::FieldAccess { receiver, field } => {
                let root = self.handle_key(receiver)?;
                Some(match field {
                    FieldSelector::Named(name) => format!("{root}.{}", name.name),
                    FieldSelector::Index(index) => format!("{root}.{index}"),
                })
            }
            _ => None,
        }
    }

    /// The first read of the handle keyed `key` inside `expr`.
    fn read_of(&self, expr: &Expr, key: &str) -> Option<String> {
        let mut search = ReadSearch {
            finder: self,
            key,
            found: None,
        };
        search.visit_expr(expr);
        search.found
    }
}

impl Visitor for Finder<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        if let ExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } = &expr.kind
            && name.name == "set"
            && self.is_cell(receiver)
            && let Some(key) = self.handle_key(receiver)
            && let Some(read) = args.iter().find_map(|arg| self.read_of(arg, &key))
        {
            self.out.push(SplitCellUpdate {
                span: expr.span,
                handle: handle_text(receiver),
                read,
            });
        }
        walk_expr(self, expr);
    }
}

struct ReadSearch<'f, 'a> {
    finder: &'f Finder<'a>,
    key: &'f str,
    found: Option<String>,
}

impl Visitor for ReadSearch<'_, '_> {
    fn visit_expr(&mut self, expr: &Expr) {
        if self.found.is_some() {
            return;
        }
        if let ExprKind::MethodCall { receiver, name, .. } = &expr.kind
            && matches!(name.name.as_str(), "get" | "with")
            && self.finder.is_cell(receiver)
            && self.finder.handle_key(receiver).as_deref() == Some(self.key)
        {
            self.found = Some(name.name.clone());
            return;
        }
        walk_expr(self, expr);
    }
}

/// The handle as the source spells it: a path, or a field path below one.
fn handle_text(expr: &Expr) -> String {
    match &expr.kind {
        ExprKind::Path(path) => path
            .segments
            .iter()
            .map(|segment| segment.name.name.as_str())
            .collect::<Vec<_>>()
            .join("::"),
        ExprKind::FieldAccess { receiver, field } => match field {
            FieldSelector::Named(name) => format!("{}.{}", handle_text(receiver), name.name),
            FieldSelector::Index(index) => format!("{}.{index}", handle_text(receiver)),
        },
        _ => "the handle".to_string(),
    }
}

/// The lint a `Mutex` held only around a cell's calls belongs to.
pub const MUTEX_AROUND_CELL_LINT: &str = "mutex_around_cell";

/// A `sync::Mutex` section whose only effects are calls on a `sync::MutexCell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutexAroundCell {
    /// The `lock()` call that opens the section.
    pub span: Span,
    /// The mutex as written.
    pub mutex: String,
    /// The first cell the section calls, as written.
    pub cell: String,
}

/// Every `Mutex` section in `sf` that does nothing but call `MutexCell`s:
/// `let guard = m.lock()` to the end of its block, or a `m.lock()`
/// statement to the `m.unlock()` that follows it.
#[must_use]
pub fn find_mutex_around_cells(
    sf: &SourceFile,
    resolutions: &Resolutions,
    table: &TypeTable,
    tcx: &TyCtxt,
) -> Vec<MutexAroundCell> {
    let mut finder = SectionFinder {
        cells: Finder {
            resolutions,
            table,
            tcx,
            out: Vec::new(),
        },
        out: Vec::new(),
    };
    finder.visit_source_file(sf);
    finder.out
}

struct SectionFinder<'a> {
    cells: Finder<'a>,
    out: Vec<MutexAroundCell>,
}

impl SectionFinder<'_> {
    fn is_mutex(&self, expr: &Expr) -> bool {
        self.cells.table.get(expr.id).is_some_and(|ty| {
            matches!(self.cells.tcx.kind(ty), Some(TyKind::Adt { def, .. })
                if self.cells.tcx.def_name(*def) == Some("sync::Mutex"))
        })
    }

    /// The mutex a `m.lock()` call locks.
    fn locked<'e>(&self, expr: &'e Expr) -> Option<&'e Expr> {
        match &expr.kind {
            ExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } if name.name == "lock" && args.is_empty() && self.is_mutex(receiver) => {
                Some(receiver)
            }
            _ => None,
        }
    }

    /// Whether `stmt` is `m.unlock()` for the mutex keyed `key`.
    fn unlocks(&self, stmt: &Stmt, key: &str) -> bool {
        let StmtKind::Expr { expr, .. } = &stmt.kind else {
            return false;
        };
        matches!(&expr.kind, ExprKind::MethodCall { receiver, name, .. }
            if name.name == "unlock" && self.cells.handle_key(receiver).as_deref() == Some(key))
    }

    /// Reports the section of `block` that opens at statement `at`, locking
    /// `mutex`, when everything it does is a cell's call.
    fn check_section(&mut self, block: &Block, at: usize, mutex: &Expr, lock_span: Span) {
        let key = self.cells.handle_key(mutex);
        let mut body: Vec<&Expr> = Vec::new();
        for stmt in &block.stmts[at + 1..] {
            if key.as_deref().is_some_and(|key| self.unlocks(stmt, key)) {
                break;
            }
            match &stmt.kind {
                StmtKind::Let {
                    init: Some(init), ..
                } => body.push(init),
                StmtKind::Let { init: None, .. } => {}
                StmtKind::Expr { expr, .. } => body.push(expr),
                StmtKind::Item(_) | StmtKind::Defer(_) => return,
            }
        }
        if let Some(tail) = &block.tail {
            body.push(tail);
        }
        let mut cell = None;
        if !body.is_empty()
            && body
                .iter()
                .all(|expr| self.only_cell_calls(expr, &mut cell))
            && let Some(cell) = cell
        {
            self.out.push(MutexAroundCell {
                span: lock_span,
                mutex: handle_text(mutex),
                cell,
            });
        }
    }

    /// Whether `expr` has no effect but calls on a `MutexCell`, noting the
    /// first such cell in `cell`.
    fn only_cell_calls(&self, expr: &Expr, cell: &mut Option<String>) -> bool {
        match &expr.kind {
            ExprKind::MethodCall { receiver, .. } if self.cells.is_cell(receiver) => {
                cell.get_or_insert_with(|| handle_text(receiver));
                true
            }
            ExprKind::Literal(_) | ExprKind::Path(_) => true,
            ExprKind::FieldAccess { receiver, .. } => self.only_cell_calls(receiver, cell),
            ExprKind::Unary { operand, .. } => self.only_cell_calls(operand, cell),
            ExprKind::Cast { value, .. } => self.only_cell_calls(value, cell),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.only_cell_calls(lhs, cell) && self.only_cell_calls(rhs, cell)
            }
            ExprKind::Index { base, index } => {
                self.only_cell_calls(base, cell) && self.only_cell_calls(index, cell)
            }
            ExprKind::Tuple(parts) => parts.iter().all(|part| self.only_cell_calls(part, cell)),
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.only_cell_calls(condition, cell)
                    && self.only_cell_calls(then_branch, cell)
                    && else_branch
                        .as_ref()
                        .is_none_or(|branch| self.only_cell_calls(branch, cell))
            }
            ExprKind::Block(block) => {
                block.stmts.iter().all(|stmt| match &stmt.kind {
                    StmtKind::Let { init, .. } => init
                        .as_ref()
                        .is_none_or(|init| self.only_cell_calls(init, cell)),
                    StmtKind::Expr { expr, .. } => self.only_cell_calls(expr, cell),
                    StmtKind::Item(_) | StmtKind::Defer(_) => false,
                }) && block
                    .tail
                    .as_ref()
                    .is_none_or(|tail| self.only_cell_calls(tail, cell))
            }
            _ => false,
        }
    }
}

impl Visitor for SectionFinder<'_> {
    fn visit_block(&mut self, block: &Block) {
        for (at, stmt) in block.stmts.iter().enumerate() {
            let lock = match &stmt.kind {
                StmtKind::Let {
                    init: Some(init), ..
                } => self.locked(init).map(|mutex| (mutex, init.span)),
                StmtKind::Expr { expr, .. } => self.locked(expr).map(|mutex| (mutex, expr.span)),
                _ => None,
            };
            if let Some((mutex, span)) = lock {
                self.check_section(block, at, mutex, span);
            }
        }
        walk_block(self, block);
    }
}
