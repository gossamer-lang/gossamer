//! Lowering patterns.

use gossamer_ast::{
    FieldPattern as AstFieldPat, Ident, Literal as AstLiteral, Mutability, NodeId,
    Pattern as AstPat, PatternKind as AstPatKind,
};
use gossamer_lex::Span;
use gossamer_resolve::Resolution;

use crate::tree::{HirFieldPat, HirPat, HirPatKind};

use super::{Extreme, Lowerer, PatKindExt, RECURSION_LIMIT, int_extreme_literal, lower_literal};

impl Lowerer<'_> {
    pub(super) fn lower_pat(&mut self, pattern: &AstPat) -> HirPat {
        let ty = self.ty_of(pattern.id);
        self.lower_pat_with_ty(pattern, ty)
    }

    pub(super) fn lower_pat_with_ty(&mut self, pattern: &AstPat, ty: gossamer_types::Ty) -> HirPat {
        if self.recursion_depth >= RECURSION_LIMIT {
            return HirPat {
                id: self.fresh(),
                span: pattern.span,
                ty,
                kind: HirPatKind::Wildcard,
            };
        }
        self.recursion_depth += 1;
        let kind = self.lower_pat_kind(pattern, ty);
        self.recursion_depth = self.recursion_depth.saturating_sub(1);
        HirPat {
            id: self.fresh(),
            span: pattern.span,
            ty,
            kind,
        }
    }

    /// Lowers a tuple-variant / tuple-struct pattern's elements, expanding a
    /// `..` rest into the wildcards it stands for (`E::C(..)` -> two wildcards
    /// for a two-field variant). The matchers compare element-for-element, so
    /// without this a `[Rest]` pattern only matches a single-field variant.
    fn lower_variant_pat_fields(
        &mut self,
        elems: &[AstPat],
        arity: Option<usize>,
        span: Span,
        ty: gossamer_types::Ty,
    ) -> Vec<HirPat> {
        let rest_pos = elems
            .iter()
            .position(|p| matches!(p.kind, AstPatKind::Rest));
        match (rest_pos, arity) {
            (Some(pos), Some(n)) => {
                let explicit = elems.len() - 1;
                let fill = n.saturating_sub(explicit);
                let mut out = Vec::with_capacity(n.max(elems.len()));
                for (i, p) in elems.iter().enumerate() {
                    if i == pos {
                        for _ in 0..fill {
                            out.push(HirPat {
                                id: self.fresh(),
                                span,
                                ty,
                                kind: HirPatKind::Wildcard,
                            });
                        }
                    } else {
                        out.push(self.lower_pat(p));
                    }
                }
                out
            }
            // Unknown arity or no rest: lower element-for-element (a lone
            // `(..)` still matches a single-field variant, as before).
            _ => elems.iter().map(|p| self.lower_pat(p)).collect(),
        }
    }

    fn lower_pat_kind(&mut self, pattern: &AstPat, ty: gossamer_types::Ty) -> HirPatKind {
        match &pattern.kind {
            AstPatKind::Wildcard => HirPatKind::Wildcard,
            AstPatKind::Rest => HirPatKind::Rest,
            AstPatKind::Ident {
                name,
                mutability,
                subpattern,
            } => {
                let mutable = matches!(mutability, Mutability::Mutable);
                if let Some(sub) = subpattern {
                    HirPatKind::At {
                        name: name.clone(),
                        mutable,
                        sub: Box::new(self.lower_pat(sub)),
                    }
                } else {
                    HirPatKind::Binding {
                        name: name.clone(),
                        mutable,
                    }
                }
            }
            AstPatKind::Literal(lit) => HirPatKind::Literal(lower_literal(lit)),
            AstPatKind::Path(path) => self.lower_path_pat(pattern.id, path, ty),
            // A tuple struct named through a module (`units::Bytes(b)`) is
            // its positional-field struct pattern, the form a bare name is
            // rewritten to while parsing.
            AstPatKind::TupleStruct { path, elems }
                if matches!(
                    self.resolutions.get(pattern.id),
                    Some(Resolution::Def {
                        kind: gossamer_resolve::DefKind::Struct,
                        ..
                    })
                ) =>
            {
                let fields: Vec<AstFieldPat> = elems
                    .iter()
                    .enumerate()
                    .map(|(i, elem)| AstFieldPat {
                        name: Ident::new(i.to_string()),
                        pattern: Some(elem.clone()),
                        id: gossamer_ast::NodeId::DUMMY,
                    })
                    .collect();
                self.lower_struct_pat(pattern.id, path, &fields, false)
            }
            AstPatKind::TupleStruct { path, elems } => {
                let name = path
                    .segments
                    .last()
                    .map_or_else(|| Ident::new("<error>"), |seg| seg.name.clone());
                // A qualified pattern resolves to the enum it names, a bare
                // imported variant to the variant itself.
                let variant_path: Option<Vec<String>> = match self.resolutions.get(pattern.id) {
                    Some(Resolution::Def {
                        def,
                        kind: gossamer_resolve::DefKind::Variant,
                    }) => self.resolutions.path_of(def).map(<[String]>::to_vec),
                    Some(Resolution::Def {
                        def,
                        kind: gossamer_resolve::DefKind::Enum,
                    }) => self.resolutions.path_of(def).map(|enum_path| {
                        let mut path = enum_path.to_vec();
                        path.push(name.name.clone());
                        path
                    }),
                    _ => None,
                };
                let arity = self
                    .ctor_arity
                    .of(variant_path.as_deref(), name.name.as_str());
                let fields = self.lower_variant_pat_fields(elems, arity, pattern.span, ty);
                HirPatKind::Variant { name, fields }
            }
            AstPatKind::Struct { path, fields, rest } => {
                self.lower_struct_pat(pattern.id, path, fields, *rest)
            }
            AstPatKind::Tuple(parts) => {
                HirPatKind::Tuple(parts.iter().map(|p| self.lower_pat(p)).collect())
            }
            AstPatKind::Slice {
                prefix,
                rest,
                suffix,
            } => HirPatKind::Slice {
                prefix: prefix.iter().map(|p| self.lower_pat(p)).collect(),
                rest: rest.as_ref().map(|r| Box::new(self.lower_pat(r))),
                suffix: suffix.iter().map(|p| self.lower_pat(p)).collect(),
            },
            AstPatKind::Or(alts) => {
                HirPatKind::Or(alts.iter().map(|p| self.lower_pat(p)).collect())
            }
            AstPatKind::Ref { inner, mutability } => HirPatKind::Ref {
                inner: Box::new(self.lower_pat(inner)),
                mutable: matches!(mutability, Mutability::Mutable),
            },
            AstPatKind::Range { lo, hi, kind } => {
                self.lower_range_pat(lo.as_ref(), hi.as_ref(), *kind, ty)
            }
            AstPatKind::Error => HirPatKind::Wildcard,
        }
        .erase_unused(ty)
    }

    /// Lowers a path pattern, resolving it to a const value, unit struct, or unit variant.
    fn lower_path_pat(
        &mut self,
        node: NodeId,
        path: &gossamer_ast::TypePath,
        ty: gossamer_types::Ty,
    ) -> HirPatKind {
        let name = path
            .segments
            .last()
            .map_or_else(|| Ident::new("<error>"), |seg| seg.name.clone());
        // A `const` named in a pattern stands for its value, the way
        // a literal written there does. A unit variant or unit struct
        // of the same name is the nominal pattern and keeps it.
        if self.names_unit_struct(node, Some(&name)) {
            // A unit struct has one value, so naming it is the
            // fieldless struct pattern its braced form spells.
            return HirPatKind::Struct {
                name,
                fields: Vec::new(),
                rest: false,
            };
        }
        // A path headed by a type (`Key::S`), or a lone name that resolves to
        // a variant or a type, is nominal whatever constant elsewhere shares
        // its last segment.
        let nominal = match self.resolutions.get(node) {
            Some(Resolution::Def { kind, .. }) if path.segments.len() > 1 => matches!(
                kind,
                gossamer_resolve::DefKind::Variant
                    | gossamer_resolve::DefKind::Enum
                    | gossamer_resolve::DefKind::Struct
                    | gossamer_resolve::DefKind::TypeAlias
            ),
            Some(Resolution::Def { kind, .. }) => matches!(
                kind,
                gossamer_resolve::DefKind::Variant
                    | gossamer_resolve::DefKind::Enum
                    | gossamer_resolve::DefKind::Struct
            ),
            _ => false,
        };
        let mut matched_ty = ty;
        while let gossamer_types::TyKind::Ref { inner, .. } = self.tcx.kind_of(matched_ty) {
            matched_ty = *inner;
        }
        // The matched enum supplies the variant identity even for generated patterns.
        let nominal = nominal
            || matches!(self.tcx.kind_of(matched_ty), gossamer_types::TyKind::Adt { def, .. }
                if self.tcx.enum_variant_names(*def).is_some_and(|names| names.contains(&name.name)));
        let const_def = self.pattern_const_def(node, path);
        match const_def.and_then(|def| self.const_literals.get(&def)) {
            Some(lit) if !nominal && !self.ctor_arity.names(name.name.as_str()) => {
                HirPatKind::Literal(lit.clone())
            }
            _ => HirPatKind::Variant {
                name,
                fields: Vec::new(),
            },
        }
    }

    /// The `const` a path pattern names, through its resolution: a whole
    /// path the resolver bound, a `use`-imported name, or a path whose head
    /// is a module, where the rest of the path is read under that module.
    fn pattern_const_def(
        &self,
        node: NodeId,
        path: &gossamer_ast::TypePath,
    ) -> Option<gossamer_resolve::DefId> {
        let (head, kind) = match self.resolutions.get(node)? {
            Resolution::Def { def, kind } => (def, Some(kind)),
            Resolution::Import { .. } => (self.resolutions.import_def(node)?, None),
            _ => return None,
        };
        if path.segments.len() == 1 || kind == Some(gossamer_resolve::DefKind::Const) {
            return Some(head);
        }
        let head_path = self.resolutions.path_of(head)?;
        let names: Vec<&str> = path.segments.iter().map(|s| s.name.name.as_str()).collect();
        // The head may be spelled through an alias (`use "id" as db`), in
        // which case the first segment is the one the resolution stands for.
        let below = match head_path.last() {
            Some(module) => names
                .iter()
                .rposition(|n| *n == module.as_str())
                .map_or(1, |i| i + 1),
            None => names
                .iter()
                .take_while(|n| matches!(**n, "crate" | "root"))
                .count(),
        };
        let mut full = head_path.to_vec();
        full.extend(names[below..].iter().map(|n| (*n).to_string()));
        self.const_literals
            .keys()
            .copied()
            .find(|def| self.resolutions.path_of(*def) == Some(full.as_slice()))
    }

    /// Lowers a braced struct pattern, naming it by its promoted module path when it has one.
    fn lower_struct_pat(
        &mut self,
        id: NodeId,
        path: &gossamer_ast::TypePath,
        fields: &[AstFieldPat],
        rest: bool,
    ) -> HirPatKind {
        let mut name = path
            .segments
            .last()
            .map_or_else(|| Ident::new("<error>"), |seg| seg.name.clone());
        // The pattern tests for the identity a literal of the same struct
        // builds its values under: the module-qualified name of a struct
        // declared in a module.
        let segments: Vec<&Ident> = path.segments.iter().map(|seg| &seg.name).collect();
        let (identity, _) = self.struct_identity(id, &segments);
        if !identity.is_empty() {
            name.name = identity;
        }
        HirPatKind::Struct {
            name,
            fields: fields.iter().map(|f| self.lower_field_pat(f)).collect(),
            rest,
        }
    }

    /// Lowers a range pattern, closing an open bound with the scrutinee type's extreme.
    fn lower_range_pat(
        &self,
        lo: Option<&AstLiteral>,
        hi: Option<&AstLiteral>,
        kind: gossamer_ast::RangeKind,
        ty: gossamer_types::Ty,
    ) -> HirPatKind {
        let inclusive = matches!(kind, gossamer_ast::RangeKind::Inclusive);
        // An open bound denotes the scrutinee type's extreme, so
        // synthesise a type-correct min/max literal and lower to a
        // closed `lo..=hi` / `lo..hi` predicate the compiled tiers
        // already handle. An open end always reaches the maximum,
        // hence inclusive of it.
        match (lo, hi) {
            (Some(lo), Some(hi)) => HirPatKind::Range {
                lo: lower_literal(lo),
                hi: lower_literal(hi),
                inclusive,
            },
            (None, Some(hi)) => HirPatKind::Range {
                lo: int_extreme_literal(self.tcx, ty, Extreme::Min),
                hi: lower_literal(hi),
                inclusive,
            },
            (Some(lo), None) => HirPatKind::Range {
                lo: lower_literal(lo),
                hi: int_extreme_literal(self.tcx, ty, Extreme::Max),
                inclusive: true,
            },
            (None, None) => HirPatKind::Wildcard,
        }
    }

    fn lower_field_pat(&mut self, field: &AstFieldPat) -> HirFieldPat {
        HirFieldPat {
            name: field.name.clone(),
            pattern: field.pattern.as_ref().map(|p| self.lower_pat(p)),
        }
    }
}
