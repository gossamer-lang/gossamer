//! Structs and enums that no finite value can fill.

use std::collections::HashSet;

use gossamer_lex::Span;
use gossamer_resolve::DefId;

use super::TypeChecker;
use crate::error::TypeError;
use crate::{ArrayLen, Ty, TyKind};

/// A declared type with, for each of its type parameters, whether the
/// argument in that position can be built.
type Instance = (DefId, Vec<bool>);

impl TypeChecker<'_> {
    /// Reports each declared struct or enum that every value of needs
    /// another value of the same type: `struct A { a: A }`, or `A` and `B`
    /// holding each other. An `Option`, a collection, or an enum variant
    /// without the type ends the chain.
    pub(super) fn check_buildable_types(&mut self) {
        let declared: Vec<(DefId, String, Span)> = std::mem::take(&mut self.declared_adts)
            .into_iter()
            .filter_map(|(id, name, span)| {
                self.resolutions
                    .definition_of(id)
                    .map(|def| (def, name, span))
            })
            .collect();
        let mut buildable: HashSet<Instance> = HashSet::new();
        let mut seen: Vec<Instance> = declared
            .iter()
            .map(|(def, _, _)| (*def, vec![true; self.adt_param_count(*def)]))
            .collect();
        // Least fixpoint: an instance is buildable once its fields (or one
        // variant's fields) are, starting from none.
        loop {
            let mut changed = false;
            let mut index = 0;
            while index < seen.len() {
                let instance = seen[index].clone();
                index += 1;
                if buildable.contains(&instance) {
                    continue;
                }
                if self.instance_buildable(&instance, &buildable, &mut seen) {
                    buildable.insert(instance);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for (def, name, span) in declared {
            let instance = (def, vec![true; self.adt_param_count(def)]);
            if !buildable.contains(&instance) {
                self.emit(TypeError::UnbuildableType { name }, span);
            }
        }
    }

    fn adt_param_count(&self, def: DefId) -> usize {
        self.struct_generic_arity.get(&def).copied().unwrap_or(0)
    }

    fn instance_buildable(
        &self,
        (def, params): &Instance,
        buildable: &HashSet<Instance>,
        seen: &mut Vec<Instance>,
    ) -> bool {
        if let Some(fields) = self.struct_fields.get(def) {
            let tys: Vec<Ty> = fields.iter().map(|(_, ty)| *ty).collect();
            return tys
                .iter()
                .all(|ty| self.ty_buildable(*ty, params, buildable, seen));
        }
        let Some(variants) = self.tcx.enum_variant_tys(*def) else {
            return true;
        };
        let variants = variants.to_vec();
        // An enum without variants is the never type a program spells on
        // purpose; it is not a recursion.
        variants.is_empty()
            || variants.iter().any(|fields| {
                fields
                    .iter()
                    .all(|ty| self.ty_buildable(*ty, params, buildable, seen))
            })
    }

    fn ty_buildable(
        &self,
        ty: Ty,
        params: &[bool],
        buildable: &HashSet<Instance>,
        seen: &mut Vec<Instance>,
    ) -> bool {
        match self.tcx.kind(ty) {
            Some(TyKind::Param { idx, .. }) => params.get(idx.0 as usize).copied().unwrap_or(true),
            Some(TyKind::Tuple(elems)) => {
                let elems = elems.clone();
                elems
                    .iter()
                    .all(|e| self.ty_buildable(*e, params, buildable, seen))
            }
            Some(TyKind::Array { elem, len }) => {
                let elem = *elem;
                // A length a const parameter fills may be zero.
                matches!(len, ArrayLen::Param(_) | ArrayLen::Concrete(0))
                    || self.ty_buildable(elem, params, buildable, seen)
            }
            Some(TyKind::Nominal { repr, .. }) => {
                let repr = *repr;
                self.ty_buildable(repr, params, buildable, seen)
            }
            Some(TyKind::Adt { def, substs }) => {
                let def = *def;
                if !self.struct_fields.contains_key(&def)
                    && self.tcx.enum_variant_tys(def).is_none()
                {
                    return true;
                }
                let args: Vec<bool> = substs
                    .types()
                    .into_iter()
                    .map(|arg| self.ty_buildable(arg, params, buildable, seen))
                    .collect();
                let mut instance = (def, args);
                instance.1.resize(self.adt_param_count(def), true);
                if buildable.contains(&instance) {
                    return true;
                }
                if !seen.contains(&instance) {
                    seen.push(instance);
                }
                false
            }
            _ => true,
        }
    }
}
