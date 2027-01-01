//! Finds functions where nothing else can reach what a `&mut` parameter points
//! to during the call, so the backend can mark the parameter `noalias`.
//!
//! The checker rejects a call whose arguments overlap (GT0043). That leaves
//! closures, shared handles such as an `impl Drop` struct, `static mut`, and
//! foreign code as other ways to reach the same data. A function is listed when
//! neither it nor any function it calls uses one of those. A program with a
//! `static mut` lists none.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use gossamer_resolve::DefId;
use gossamer_types::{Ty, TyCtxt, TyKind};

use crate::ir::{Body, ConstValue, Local, Operand, Rvalue, StatementKind, Terminator};

/// Standard library types use ids from here up.
const RESERVED_IDS: u32 = u32::MAX - 1024;

/// The names of the functions whose `&mut` parameters can be `noalias`.
#[must_use]
pub fn bodies_with_exclusive_refs(bodies: &[Body], tcx: &TyCtxt) -> HashSet<String> {
    // `grow(&mut ITEMS)` passes a static's address, and the runtime can call a
    // user `cmp` or `fmt` that reads `ITEMS` while `grow` runs.
    if bodies.iter().any(touches_a_static) {
        return HashSet::new();
    }
    let index: HashMap<&str, usize> = bodies
        .iter()
        .enumerate()
        .map(|(i, body)| (body.name.as_str(), i))
        .collect();
    let name_of_def: HashMap<DefId, &str> = bodies
        .iter()
        .filter_map(|body| body.def.map(|def| (def, body.name.as_str())))
        .collect();
    let mut plain = PlainTypes {
        tcx,
        known: HashMap::new(),
    };
    let mut callees: Vec<Vec<usize>> = Vec::with_capacity(bodies.len());
    let mut holds: Vec<bool> = Vec::with_capacity(bodies.len());
    for body in bodies {
        let calls = program_callees(body, &index, &name_of_def);
        holds.push(calls.is_some() && reaches_no_shared_state(body, &mut plain));
        callees.push(calls.unwrap_or_default());
    }
    // A function that calls an unlisted function is unlisted too, so repeat
    // until nothing changes.
    loop {
        let mut changed = false;
        for i in 0..bodies.len() {
            if holds[i] && callees[i].iter().any(|callee| !holds[*callee]) {
                holds[i] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    bodies
        .iter()
        .zip(holds)
        .filter(|(_, holds)| *holds)
        .map(|(body, _)| body.name.clone())
        .collect()
}

/// Whether `body` reads or writes a `static mut`.
fn touches_a_static(body: &Body) -> bool {
    body.blocks.iter().any(|block| {
        block.stmts.iter().any(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::StaticStore { .. }
                    | StatementKind::Assign {
                        rvalue: Rvalue::StaticLoad(_),
                        ..
                    }
            )
        })
    })
}

/// The functions `body` calls, or `None` if it calls an unknown one.
fn program_callees(
    body: &Body,
    index: &HashMap<&str, usize>,
    name_of_def: &HashMap<DefId, &str>,
) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for block in &body.blocks {
        let Terminator::Call { callee, .. } = &block.terminator else {
            continue;
        };
        let name = match callee {
            Operand::Const(ConstValue::Str(name)) => name.as_str(),
            Operand::FnRef { def, .. } => name_of_def.get(def).copied()?,
            _ => return None,
        };
        match index.get(name) {
            Some(callee) => out.push(*callee),
            None if runs_program_code(name) => return None,
            None => {}
        }
    }
    Some(out)
}

/// Whether the runtime function `name` can run any user `drop`, which
/// collecting cycles does.
fn runs_program_code(name: &str) -> bool {
    name.contains("collect_cycles")
}

/// Whether every local in `body` is plain data and no statement calls foreign
/// code or uses a function as a value. Does not look at the functions it calls.
fn reaches_no_shared_state(body: &Body, plain: &mut PlainTypes<'_>) -> bool {
    let locals = u32::try_from(body.locals.len()).unwrap_or(u32::MAX);
    if !(0..locals).all(|local| plain.is_plain(body.local_ty(Local(local)))) {
        return false;
    }
    body.blocks.iter().all(|block| {
        let quiet_stmts = block.stmts.iter().all(|stmt| match &stmt.kind {
            StatementKind::Assign { rvalue, .. } => match rvalue {
                Rvalue::Use(operand) => !is_fn_ref(operand),
                Rvalue::Aggregate { operands, .. } => !operands.iter().any(is_fn_ref),
                Rvalue::CallIntrinsic { name, args } => {
                    !reaches_past_the_program(name) && !args.iter().any(is_fn_ref)
                }
                _ => true,
            },
            _ => true,
        });
        let quiet_call = match &block.terminator {
            Terminator::Call { args, .. } => !args.iter().any(is_fn_ref),
            _ => true,
        };
        quiet_stmts && quiet_call
    })
}

/// Whether the intrinsic `name` calls foreign code, reads a foreign global,
/// or puts a function's address in a value.
fn reaches_past_the_program(name: &str) -> bool {
    name.starts_with("gos_ffi")
        || name.starts_with("gos_foreign")
        || name == "gos_fn_addr"
        || runs_program_code(name)
}

fn is_fn_ref(operand: &Operand) -> bool {
    matches!(operand, Operand::FnRef { .. })
}

/// Checks whether types are plain data: no closure, shared handle, or value
/// whose type is only known at run time, at any depth.
struct PlainTypes<'a> {
    tcx: &'a TyCtxt,
    known: HashMap<Ty, bool>,
}

impl PlainTypes<'_> {
    fn is_plain(&mut self, ty: Ty) -> bool {
        if let Some(known) = self.known.get(&ty) {
            return *known;
        }
        let mut seen = HashSet::from([ty]);
        let mut pending = vec![ty];
        while let Some(next) = pending.pop() {
            let parts = match self.known.get(&next) {
                Some(true) => continue,
                Some(false) => None,
                None => self.parts(next),
            };
            let Some(parts) = parts else {
                self.known.insert(ty, false);
                return false;
            };
            pending.extend(parts.into_iter().filter(|part| seen.insert(*part)));
        }
        // Every type reached was plain, so each of them is plain too.
        self.known.extend(seen.into_iter().map(|ty| (ty, true)));
        true
    }

    /// The types a value of `ty` contains, or `None` if `ty` is not plain data
    /// whatever it contains.
    fn parts(&self, ty: Ty) -> Option<Vec<Ty>> {
        let tcx = self.tcx;
        match tcx.kind_of(ty) {
            TyKind::Int(_)
            | TyKind::Float(_)
            | TyKind::Bool
            | TyKind::Char
            | TyKind::Unit
            | TyKind::Never
            | TyKind::String
            | TyKind::Duration
            | TyKind::Instant
            | TyKind::Simd { .. } => Some(Vec::new()),
            TyKind::Range(inner)
            | TyKind::Vec(inner)
            | TyKind::Slice(inner)
            | TyKind::Array { elem: inner, .. }
            | TyKind::Ref { inner, .. } => Some(vec![*inner]),
            TyKind::HashMap { key, value, .. } => Some(vec![*key, *value]),
            TyKind::Tuple(elems) => Some(elems.clone()),
            TyKind::Adt { def, .. } if tcx.is_drop_type(*def) => None,
            TyKind::Adt { def, substs } if def.local >= RESERVED_IDS => {
                let option_or_result = def.local >= u32::MAX - 1;
                (option_or_result || tcx.is_container_handle(ty)).then(|| substs.types().clone())
            }
            TyKind::Adt { def, substs } => match tcx.adt_field_tys(*def, substs) {
                Some(fields) => Some(fields.to_vec()),
                None => tcx
                    .enum_variant_tys_of(*def, substs)
                    .map(|variants| variants.iter().flatten().copied().collect()),
            },
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::reaches_past_the_program;

    #[test]
    fn a_foreign_call_reaches_past_the_program() {
        assert!(reaches_past_the_program("gos_ffi_call:i>i::abs"));
        assert!(reaches_past_the_program("gos_fn_addr"));
        assert!(!reaches_past_the_program("gos_load"));
    }
}
