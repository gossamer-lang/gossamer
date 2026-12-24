//! The functions a program uses as values.
//!
//! A call through a function value names no callee, so what the callee does
//! with a parameter is what every function that value can be does with it.
//! Those are the functions and closures of the program used as anything but
//! the callee of a direct call. A function value from elsewhere (the standard
//! library, a variant's constructor) is known by its signature only, and
//! nothing is assumed of it.

use std::collections::{HashMap, HashSet};

use gossamer_hir::{HirBlock, HirExpr, HirExprKind, HirFn, HirItemKind, HirProgram, HirStmtKind};
use gossamer_resolve::DefId;
use gossamer_types::{FnSig, Ty, TyCtxt, TyKind};

use super::escape::pat_binding_names;

/// A function of the program: a declared one, or a lifted closure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FnKey<'a> {
    Def(DefId),
    Closure(&'a str),
}

/// The functions a call through a function value can reach.
#[derive(Debug, Default)]
pub(crate) struct FnValues<'a> {
    /// Functions of the program, each with the parameters a caller hands it:
    /// a capturing closure's environment is not one of them.
    known: HashMap<FnKey<'a>, &'a [gossamer_hir::HirParam]>,
    /// Signatures of the function values that come from elsewhere.
    foreign: Vec<FnSig>,
    /// A function value of unknown signature exists, so any call can reach it.
    opaque: bool,
}

impl<'a> FnValues<'a> {
    pub(crate) fn collect(
        program: &'a HirProgram,
        tcx: &'a TyCtxt,
        lifted: &HashMap<&'a str, &'a HirFn>,
    ) -> Self {
        let mut declared: HashMap<DefId, &HirFn> = HashMap::new();
        for item in &program.items {
            if let (HirItemKind::Fn(f), Some(def)) = (&item.kind, item.def) {
                declared.insert(def, f);
            }
        }
        let mut walk = Walk {
            tcx,
            declared,
            lifted,
            bound: HashSet::new(),
            out: Self::default(),
        };
        for item in &program.items {
            match &item.kind {
                HirItemKind::Fn(f) => walk.function(f),
                HirItemKind::Impl(imp) => imp.methods.iter().for_each(|m| walk.function(m)),
                HirItemKind::Trait(tr) => tr.methods.iter().for_each(|m| walk.function(m)),
                HirItemKind::Const(c) => walk.initializer(&c.value),
                HirItemKind::Static(s) => walk.initializer(&s.value),
                HirItemKind::Adt(_) => {}
            }
        }
        walk.out
    }

    /// The functions of the program a call taking `inputs` can reach, or
    /// `None` when it can reach one from elsewhere.
    pub(crate) fn reached(&self, tcx: &TyCtxt, inputs: &[Ty]) -> Option<Vec<FnKey<'a>>> {
        let foreign = self
            .foreign
            .iter()
            .any(|sig| all_may_be(tcx, sig.inputs.iter().copied(), inputs));
        if self.opaque || foreign {
            return None;
        }
        Some(
            self.known
                .iter()
                .filter(|(_, params)| all_may_be(tcx, params.iter().map(|p| p.ty), inputs))
                .map(|(key, _)| *key)
                .collect(),
        )
    }

    /// The position in its declaration of the parameter a caller hands `key`
    /// at `position`.
    pub(crate) fn declared_position(
        &self,
        key: FnKey<'a>,
        position: usize,
        lifted: &HashMap<&'a str, &'a HirFn>,
    ) -> Option<usize> {
        let FnKey::Closure(name) = key else {
            return Some(position);
        };
        let handed = self.known.get(&key)?.len();
        let declared = lifted.get(name)?.params.len();
        Some(position + declared.checked_sub(handed)?)
    }
}

/// The parameters a call through `callee` hands over, when `callee` is a
/// function value and not the name of a function.
pub(crate) fn called_signature<'t>(tcx: &'t TyCtxt, callee: &HirExpr) -> Option<&'t FnSig> {
    let mut ty = callee.ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    match tcx.kind_of(ty) {
        TyKind::FnPtr(sig) | TyKind::FnTrait(sig) => Some(sig),
        _ => None,
    }
}

struct Walk<'a, 'w> {
    tcx: &'a TyCtxt,
    declared: HashMap<DefId, &'a HirFn>,
    lifted: &'w HashMap<&'a str, &'a HirFn>,
    /// Every name the function being walked binds.
    bound: HashSet<String>,
    out: FnValues<'a>,
}

impl<'a> Walk<'a, '_> {
    fn function(&mut self, f: &'a HirFn) {
        let Some(body) = &f.body else {
            return;
        };
        self.bound.clear();
        for p in &f.params {
            self.bind(&p.pattern);
        }
        self.bindings_in_block(&body.block);
        self.block(&body.block);
    }

    fn initializer(&mut self, value: &'a HirExpr) {
        self.bound.clear();
        self.bindings_in(value);
        self.expr(value);
    }

    fn bind(&mut self, pattern: &gossamer_hir::HirPat) {
        let mut names = Vec::new();
        pat_binding_names(pattern, &mut names);
        self.bound.extend(names);
    }

    fn bindings_in_block(&mut self, block: &HirBlock) {
        for stmt in &block.stmts {
            if let HirStmtKind::Let { pattern, .. } = &stmt.kind {
                self.bind(pattern);
            }
        }
        gossamer_hir::for_each_child_expr_in_block(block, &mut |e| self.bindings_in(e));
    }

    fn bindings_in(&mut self, e: &HirExpr) {
        match &e.kind {
            HirExprKind::Block(block) => return self.bindings_in_block(block),
            HirExprKind::Match { arms, .. } => arms.iter().for_each(|arm| self.bind(&arm.pattern)),
            HirExprKind::Closure { params, .. } => {
                for p in params {
                    self.bind(&p.pattern);
                }
            }
            HirExprKind::Select { arms } => {
                for arm in arms {
                    if let gossamer_hir::HirSelectOp::Recv { pattern, .. } = &arm.op {
                        self.bind(pattern);
                    }
                }
            }
            _ => {}
        }
        gossamer_hir::for_each_child_expr(e, &mut |child| self.bindings_in(child));
    }

    fn block(&mut self, block: &'a HirBlock) {
        gossamer_hir::for_each_child_expr_in_block(block, &mut |e| self.expr(e));
    }

    fn expr(&mut self, e: &'a HirExpr) {
        match &e.kind {
            HirExprKind::Path { segments, def } => self.named(e, segments, *def),
            HirExprKind::LiftedClosure { name, captures } => {
                match self.lifted.get_key_value(name.name.as_str()) {
                    Some((&name, f)) => {
                        let env = usize::from(!captures.is_empty());
                        let handed = f.params.get(env..).unwrap_or_default();
                        self.out.known.insert(FnKey::Closure(name), handed);
                    }
                    None => self.foreign(e.ty),
                }
                for c in captures {
                    self.expr(c);
                }
            }
            HirExprKind::Closure { .. } => {
                self.foreign(e.ty);
                gossamer_hir::for_each_child_expr(e, &mut |child| self.expr(child));
            }
            HirExprKind::Call { callee, args } => {
                if matches!(callee.kind, HirExprKind::Path { .. }) {
                    if !self.is_own_or_passes_on(callee) {
                        self.answered(e.ty);
                    }
                } else {
                    self.expr(callee);
                }
                for a in args {
                    self.expr(a);
                }
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                // A container hands back the function values it was given.
                let mut given = Vec::new();
                for value in std::iter::once(&**receiver).chain(args) {
                    self.signatures(value.ty, &mut given, &mut HashSet::new());
                }
                if given.is_empty() {
                    self.answered(e.ty);
                }
                gossamer_hir::for_each_child_expr(e, &mut |child| self.expr(child));
            }
            _ => gossamer_hir::for_each_child_expr(e, &mut |child| self.expr(child)),
        }
    }

    /// A name used as a value.
    fn named(&mut self, e: &HirExpr, segments: &[gossamer_ast::Ident], def: Option<DefId>) {
        if let Some(def) = def
            && let Some(f) = self.declared.get(&def)
            && f.body.is_some()
        {
            self.out.known.insert(FnKey::Def(def), &f.params);
            return;
        }
        let is_local =
            def.is_none() && matches!(segments, [only] if self.bound.contains(&only.name));
        if !is_local {
            self.foreign(e.ty);
        }
    }

    /// Whether a call of `callee` answers no function value the walk does not
    /// see: it runs the program's own code, or answers what it was given.
    fn is_own_or_passes_on(&self, callee: &HirExpr) -> bool {
        let HirExprKind::Path { segments, def } = &callee.kind else {
            return false;
        };
        if let Some(def) = def {
            return self.declared.get(def).is_some_and(|f| f.body.is_some())
                || self.tcx.struct_field_tys(*def).is_some()
                || self.tcx.enum_variant_tys(*def).is_some();
        }
        match segments.as_slice() {
            [only] => {
                matches!(
                    only.name.as_str(),
                    "Some" | "Ok" | "Err" | "__struct" | "gos_load"
                ) || self.bound.contains(&only.name)
            }
            _ => false,
        }
    }

    /// Notes the function values an answer of type `ty` can hold.
    fn answered(&mut self, ty: Ty) {
        let mut found = Vec::new();
        self.signatures(ty, &mut found, &mut HashSet::new());
        self.out.foreign.extend(found);
    }

    /// Notes a function value of type `ty` the walk cannot name.
    fn foreign(&mut self, ty: Ty) {
        if matches!(
            self.tcx.kind_of(ty),
            TyKind::FnDef { .. } | TyKind::Closure { .. }
        ) {
            self.out.opaque = true;
        }
        self.answered(ty);
    }

    /// Adds to `out` the signature of every function a value of `ty` can hold.
    fn signatures(&self, ty: Ty, out: &mut Vec<FnSig>, seen: &mut HashSet<Ty>) {
        if !seen.insert(ty) {
            return;
        }
        match self.tcx.kind_of(ty) {
            TyKind::FnPtr(sig) | TyKind::FnTrait(sig) => out.push(sig.clone()),
            TyKind::Ref { inner, .. } | TyKind::Vec(inner) | TyKind::Slice(inner) => {
                self.signatures(*inner, out, seen);
            }
            TyKind::Array { elem, .. } => self.signatures(*elem, out, seen),
            TyKind::Tuple(elems) => elems.iter().for_each(|t| self.signatures(*t, out, seen)),
            TyKind::HashMap { key, value, .. } => {
                self.signatures(*key, out, seen);
                self.signatures(*value, out, seen);
            }
            TyKind::Adt { def, substs } => {
                for t in substs.types() {
                    self.signatures(t, out, seen);
                }
                for t in self.tcx.struct_field_tys(*def).unwrap_or_default() {
                    self.signatures(*t, out, seen);
                }
                for t in self
                    .tcx
                    .enum_variant_tys(*def)
                    .unwrap_or_default()
                    .iter()
                    .flatten()
                {
                    self.signatures(*t, out, seen);
                }
            }
            _ => {}
        }
    }
}

fn all_may_be(tcx: &TyCtxt, declared: impl ExactSizeIterator<Item = Ty>, called: &[Ty]) -> bool {
    declared.len() == called.len() && declared.zip(called).all(|(a, b)| may_be(tcx, a, *b))
}

/// Whether a parameter of type `a` can be handed a value of type `b` in some
/// instantiation: a type not yet known is any type, and the sequence types
/// coerce to one another.
fn may_be(tcx: &TyCtxt, a: Ty, b: Ty) -> bool {
    if a == b {
        return true;
    }
    let each = |xs: &[Ty], ys: &[Ty]| {
        xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| may_be(tcx, *x, *y))
    };
    match (tcx.kind_of(a), tcx.kind_of(b)) {
        (TyKind::Param { .. } | TyKind::Var(_) | TyKind::Error, _)
        | (_, TyKind::Param { .. } | TyKind::Var(_) | TyKind::Error) => true,
        (TyKind::Ref { inner, .. }, _) => may_be(tcx, *inner, b),
        (_, TyKind::Ref { inner, .. }) => may_be(tcx, a, *inner),
        (
            TyKind::Vec(x) | TyKind::Slice(x) | TyKind::Array { elem: x, .. },
            TyKind::Vec(y) | TyKind::Slice(y) | TyKind::Array { elem: y, .. },
        ) => may_be(tcx, *x, *y),
        (TyKind::Tuple(xs), TyKind::Tuple(ys)) => each(xs, ys),
        (TyKind::Adt { def: x, substs: xs }, TyKind::Adt { def: y, substs: ys }) => {
            x == y && each(&xs.types(), &ys.types())
        }
        (
            TyKind::HashMap {
                key: ka, value: va, ..
            },
            TyKind::HashMap {
                key: kb, value: vb, ..
            },
        ) => may_be(tcx, *ka, *kb) && may_be(tcx, *va, *vb),
        (TyKind::Int(_), TyKind::Int(_)) | (TyKind::Float(_), TyKind::Float(_)) => false,
        (x, y) => {
            std::mem::discriminant(x) == std::mem::discriminant(y)
                || (is_callable(x) && is_callable(y))
        }
    }
}

fn is_callable(kind: &TyKind) -> bool {
    matches!(
        kind,
        TyKind::FnPtr(_) | TyKind::FnTrait(_) | TyKind::FnDef { .. } | TyKind::Closure { .. }
    )
}
