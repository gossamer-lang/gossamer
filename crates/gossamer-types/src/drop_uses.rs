//! Refusals for types with `impl Drop`.
//!
//! A drop type is a shared handle: `let b = a` shares one value, and `drop`
//! runs once, when the last reference goes. Its fields live in one record, so
//! the type is a struct whose field types are known where it is declared; and
//! `clone()` would make a second value owning the same resource, which `drop`
//! would then release twice.

#![forbid(unsafe_code)]

use std::collections::HashSet;

use gossamer_ast::visitor::{Visitor, walk_expr, walk_item};
use gossamer_ast::{
    Expr, ExprKind, Item, ItemKind, SourceFile, StructDecl, TraitBound, Type, TypeKind,
};

use gossamer_resolve::{DefId, Resolution, Resolutions};

use crate::{TyCtxt, TyKind, TypeDiagnostic, TypeError, TypeTable};

/// The refusals of `impl Drop` on a type that cannot hold it, and of
/// `clone()` on a drop value.
#[must_use]
pub fn check_drop_uses(
    sf: &SourceFile,
    resolutions: &Resolutions,
    table: &TypeTable,
    tcx: &TyCtxt,
) -> Vec<TypeDiagnostic> {
    let mut decls = Decls {
        resolutions,
        generic_structs: HashSet::new(),
        enums: HashSet::new(),
        drop_types: HashSet::new(),
        refused: Vec::new(),
        impls: Vec::new(),
    };
    decls.visit_source_file(sf);
    let mut out = Vec::new();
    for (name, span, reason) in &decls.refused {
        out.push(TypeDiagnostic {
            error: TypeError::DropTypeShape {
                ty: name.clone(),
                reason: (*reason).to_string(),
            },
            span: *span,
        });
    }
    let mut walk = Clones {
        table,
        tcx,
        drop_types: &decls.drop_types,
        out: Vec::new(),
    };
    walk.visit_source_file(sf);
    out.extend(walk.out);
    out.into_iter()
        .filter(|diag| sf.is_program_text(diag.span))
        .collect()
}

fn is_drop_bound(bound: &TraitBound) -> bool {
    bound
        .path
        .segments
        .last()
        .is_some_and(|segment| segment.name.name == "Drop")
}

/// The name a path type ends in, and whether it carries generic arguments.
fn type_name(ty: &Type) -> Option<(String, bool)> {
    let TypeKind::Path(path) = &ty.kind else {
        return None;
    };
    let last = path.segments.last()?;
    Some((last.name.name.clone(), !last.generics.is_empty()))
}

/// One `impl Drop`: the definition its type resolves to, the name it wrote,
/// whether it is generic, and where it is.
type DropImpl = (Option<DefId>, String, bool, gossamer_lex::Span);

/// The program's structs and enums and its `impl Drop`s, each by the
/// definition it resolves to: modules may each declare a type of one name.
struct Decls<'a> {
    resolutions: &'a Resolutions,
    generic_structs: HashSet<DefId>,
    enums: HashSet<DefId>,
    drop_types: HashSet<DefId>,
    refused: Vec<(String, gossamer_lex::Span, &'static str)>,
    impls: Vec<DropImpl>,
}

impl Decls<'_> {
    fn note_struct(&mut self, item: &Item, decl: &StructDecl) {
        let def = self.resolutions.definition_of(item.id);
        let generic = !decl.generics.params.is_empty();
        if generic && let Some(def) = def {
            self.generic_structs.insert(def);
        }
        if decl.traits.iter().any(is_drop_bound) {
            self.impls
                .push((def, decl.name.name.clone(), generic, item.span));
        }
    }

    /// The definition the type `ty` of an `impl Drop` names, if it resolved.
    fn named(&self, ty: &Type) -> Option<DefId> {
        match self.resolutions.get(ty.id) {
            Some(Resolution::Def { def, .. }) => Some(def),
            _ => None,
        }
    }
}

impl Visitor for Decls<'_> {
    fn visit_source_file(&mut self, sf: &SourceFile) {
        for item in &sf.items {
            self.visit_item(item);
        }
        let impls = std::mem::take(&mut self.impls);
        for (def, name, generic, span) in impls {
            if def.is_some_and(|def| self.enums.contains(&def)) {
                self.refused.push((name, span, "an enum"));
            } else if generic || def.is_some_and(|def| self.generic_structs.contains(&def)) {
                self.refused.push((name, span, "generic"));
            } else if let Some(def) = def {
                self.drop_types.insert(def);
            }
        }
    }

    fn visit_item(&mut self, item: &Item) {
        match &item.kind {
            ItemKind::Struct(decl) => self.note_struct(item, decl),
            ItemKind::Enum(decl) => {
                let def = self.resolutions.definition_of(item.id);
                if let Some(def) = def {
                    self.enums.insert(def);
                }
                if decl.traits.iter().any(is_drop_bound) {
                    self.impls
                        .push((def, decl.name.name.clone(), false, item.span));
                }
            }
            ItemKind::Impl(decl) => {
                if decl.trait_ref.as_ref().is_some_and(is_drop_bound)
                    && let Some((name, has_args)) = type_name(&decl.self_ty)
                {
                    let generic = has_args || !decl.generics.params.is_empty();
                    let def = self.named(&decl.self_ty);
                    self.impls.push((def, name, generic, item.span));
                }
            }
            _ => {}
        }
        walk_item(self, item);
    }
}

struct Clones<'a> {
    table: &'a TypeTable,
    tcx: &'a TyCtxt,
    drop_types: &'a HashSet<DefId>,
    out: Vec<TypeDiagnostic>,
}

impl Visitor for Clones<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        if let ExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } = &expr.kind
            && name.name == "clone"
            && args.is_empty()
            && let Some(mut ty) = self.table.get(receiver.id)
        {
            while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
                ty = *inner;
            }
            if let Some(TyKind::Adt { def, .. }) = self.tcx.kind(ty)
                && self.drop_types.contains(def)
                && let Some(type_name) = self.tcx.def_name(*def)
                && let Some(short) = type_name.rsplit("::").next()
            {
                self.out.push(TypeDiagnostic {
                    error: TypeError::DropClone {
                        ty: short.to_string(),
                    },
                    span: expr.span,
                });
            }
        }
        walk_expr(self, expr);
    }
}
