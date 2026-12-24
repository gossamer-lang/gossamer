//! Which iterators walk a place the function can still write.

use std::collections::HashSet;

use gossamer_ast::Ident;
use gossamer_hir::{HirBlock, HirExpr, HirExprKind, HirId, HirUnaryOp, for_each_child_expr};
use gossamer_resolve::DefId;
use gossamer_types::{Ty, TyCtxt, TyKind};

use super::{FnBuilder, MutStatics};
use crate::bytecode::{Op, Reg, WideOp};
use crate::value::RuntimeResult;

/// The roots whose places may be written while an iterator walks them.
#[derive(Clone, Copy)]
struct Writable<'a> {
    written: &'a HashSet<String>,
    statics: &'a MutStatics,
}

impl Writable<'_> {
    /// The name `root` is known by when it may be written.
    fn name_of(self, root: Root<'_>) -> Option<String> {
        if let [local] = root.segments
            && root.def.is_none()
            && self.written.contains(&local.name)
        {
            return Some(local.name.clone());
        }
        match self.statics.resolve(root.segments, root.def) {
            Some((global, true)) => Some(global),
            _ => None,
        }
    }
}

/// The iterators of one body that see the writes to the place they walk.
#[derive(Default)]
pub(crate) struct WalkedPlaces {
    /// The places of the `place.iter()` calls whose iterator outlives the
    /// chain it starts.
    places: HashSet<HirId>,
    /// The locals and statics those places belong to.
    roots: HashSet<String>,
}

impl WalkedPlaces {
    /// The kept iterators of `block` over places of the locals in `written`
    /// and of any `static mut`, which another function may write.
    pub(crate) fn in_block(
        tcx: &TyCtxt,
        block: &HirBlock,
        written: &HashSet<String>,
        statics: &MutStatics,
    ) -> Self {
        let mut found = Self::default();
        let writable = Writable { written, statics };
        gossamer_hir::for_each_child_expr_in_block(block, &mut |expr| {
            found.visit(tcx, expr, writable, false);
        });
        found
    }

    /// The kept iterators of a closure's `body`.
    pub(crate) fn in_expr(
        tcx: &TyCtxt,
        body: &HirExpr,
        written: &HashSet<String>,
        statics: &MutStatics,
    ) -> Self {
        let mut found = Self::default();
        found.visit(tcx, body, Writable { written, statics }, false);
        found
    }

    /// `drained` says the chain `expr` belongs to ends in an answer that is
    /// no iterator, so nothing of the program runs while it is walked but
    /// closures, whose writes the chain's source is kept from already.
    fn visit(&mut self, tcx: &TyCtxt, expr: &HirExpr, writable: Writable<'_>, drained: bool) {
        let drained = match &expr.kind {
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                if !drained
                    && name.name == "iter"
                    && args.is_empty()
                    && is_list(tcx, receiver.ty)
                    && let Some(root) = place_root(receiver)
                    && let Some(root) = writable.name_of(root)
                {
                    self.places.insert(receiver.id);
                    self.roots.insert(root);
                }
                drained || !matches!(tcx.kind(expr.ty), Some(TyKind::Iterator(_)))
            }
            _ => false,
        };
        for_each_child_expr(expr, &mut |child| self.visit(tcx, child, writable, drained));
    }
}

fn is_sequence(tcx: &TyCtxt, ty: Ty) -> bool {
    match tcx.kind(ty) {
        Some(TyKind::Ref { inner, .. }) => is_sequence(tcx, *inner),
        Some(TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Array { .. }) => true,
        _ => false,
    }
}

/// Whether an iterator over a value of type `ty` sees later writes to it: one
/// over a fixed array walks the elements the array held when it was made.
fn is_list(tcx: &TyCtxt, ty: Ty) -> bool {
    match tcx.kind(ty) {
        Some(TyKind::Ref { inner, .. }) => is_list(tcx, *inner),
        Some(TyKind::Vec(_) | TyKind::Slice(_)) => true,
        _ => false,
    }
}

/// The path of the local or static a place expression starts from.
#[derive(Clone, Copy)]
struct Root<'a> {
    segments: &'a [Ident],
    def: Option<DefId>,
}

fn place_root(expr: &HirExpr) -> Option<Root<'_>> {
    match &expr.kind {
        HirExprKind::Path { segments, def } => Some(Root {
            segments,
            def: *def,
        }),
        HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            place_root(receiver)
        }
        HirExprKind::Index { base, .. } => place_root(base),
        _ => None,
    }
}

impl FnBuilder<'_> {
    /// Ties `iter`, the answer of `receiver.iter()`, to the place it walks
    /// when the function may write that place meanwhile.
    pub(crate) fn tie_iterator_to_place(
        &mut self,
        receiver: &HirExpr,
        iter: Reg,
    ) -> RuntimeResult<()> {
        if !self.walked.places.contains(&receiver.id) {
            return Ok(());
        }
        if let Some((root, path)) = self.place_steps(receiver)? {
            self.push_wide(WideOp::WalkPlace {
                iter,
                root: root.reg,
                path,
            });
        } else if let Some(place) = self.static_place_steps(receiver)? {
            // The walked place takes a buffer of its own, which the static
            // holds from here on.
            self.push_wide(WideOp::WalkPlace {
                iter,
                root: place.value,
                path: place.path,
            });
            self.emit(Op::StoreStatic {
                name_idx: place.name_idx,
                src: place.value,
            });
        }
        Ok(())
    }

    /// Tells the iterators over the place holding `old` that the method
    /// `name` answered `new` as what the place holds next.
    pub(crate) fn note_rewritten(&mut self, name: &str, old: Reg, new: Reg) {
        let resized = !matches!(
            name,
            "sort"
                | "sort_by"
                | "sort_by_key"
                | "reverse"
                | "swap"
                | "fill"
                | "copy_within"
                | "copy_from_slice"
        );
        self.push_wide(WideOp::SourceRewritten { old, new, resized });
    }

    /// The reference to a sequence an assignment to `place` writes through.
    pub(crate) fn sequence_reference_of<'e>(&self, place: &'e HirExpr) -> Option<&'e HirExpr> {
        let reference = match &place.kind {
            HirExprKind::Unary {
                op: HirUnaryOp::Deref,
                operand,
            } => operand.as_ref(),
            HirExprKind::Path { .. } => place,
            _ => return None,
        };
        (matches!(self.tcx.kind(reference.ty), Some(TyKind::Ref { .. }))
            && is_sequence(self.tcx, reference.ty))
        .then_some(reference)
    }

    fn push_wide(&mut self, op: WideOp) {
        let idx = u16::try_from(self.wide_ops.len()).expect("wide_ops index overflow");
        self.wide_ops.push(op);
        self.emit(Op::Wide { idx });
    }

    /// Copies `src` to `dst` with buffers no iterator walks.
    pub(crate) fn emit_detach(&mut self, dst: Reg, src: Reg) {
        self.push_wide(WideOp::Detach { dst, src });
    }

    /// Whether `expr` reads a place that belongs to a local some kept
    /// iterator walks, or to a `static mut` one of any function may, so a copy
    /// of it needs a buffer of its own.
    pub(crate) fn copies_walked_place(&self, expr: &HirExpr) -> bool {
        place_root(expr).is_some_and(|root| {
            if self.path_local(root.segments).is_some() {
                return matches!(root.segments, [local] if self.walked.roots.contains(&local.name));
            }
            matches!(
                self.mut_statics.resolve(root.segments, root.def),
                Some((_, true))
            )
        }) && !matches!(
            self.tcx.kind(expr.ty),
            Some(TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_))
        )
    }
}
