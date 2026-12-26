//! Which bodies check the room left on their stack as they are entered.
//!
//! A goroutine starts on a short stack and continues on a large one when
//! that runs low (`gossamer_coro::on_large_stack`). The switch happens on
//! entry to a function, so every path that could use up the short stack
//! passes through a function that checks: one that calls itself directly or
//! through others, one a function pointer or the runtime can reach, and one
//! that ends a long chain of calls. A body with a large frame takes the
//! large stack whenever it runs on a short one, before its frame exists, and
//! so does a body that calls C or a Rust binding, which check nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use gossamer_mir::{Body, ConstValue, Operand, Terminator};
use gossamer_types::TyCtxt;

/// How a body checks its stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StackCheck {
    /// The body compares its stack pointer with the limit once its frame is
    /// made.
    InBody,
    /// The body runs on a large stack whenever it is entered on a short
    /// one: its frame is too large to make before a check, or it calls
    /// foreign code. A wrapper under the body's name decides and calls the
    /// body.
    Wrapper,
}

/// Frames above this many estimated bytes are made only after the check.
const LARGE_FRAME_BYTES: u64 = 8 * 1024;

/// Estimated bytes of frames that may stack up between two checks.
const CHAIN_BYTES: u64 = 32 * 1024;

/// What a frame costs beyond its locals: the return address, saved registers
/// and spills.
const FRAME_OVERHEAD_BYTES: u64 = 128;

/// The bodies that check their stack, by MIR name. `direct` is
/// `collect_direct_bodies`: the bodies only direct calls reach.
pub(crate) fn collect_stack_checks(
    all_bodies: &[Body],
    tcx: &TyCtxt,
    direct: &BTreeSet<String>,
) -> BTreeMap<String, StackCheck> {
    let index_of_name: HashMap<&str, usize> = all_bodies
        .iter()
        .enumerate()
        .map(|(index, body)| (body.name.as_str(), index))
        .collect();
    let index_of_def: HashMap<gossamer_resolve::DefId, usize> = all_bodies
        .iter()
        .enumerate()
        .filter_map(|(index, body)| body.def.map(|def| (def, index)))
        .collect();
    let edges: Vec<Vec<usize>> = all_bodies
        .iter()
        .map(|body| {
            let mut callees: Vec<usize> = body
                .blocks
                .iter()
                .filter_map(|block| match &block.terminator {
                    Terminator::Call {
                        callee: Operand::Const(ConstValue::Str(name)),
                        ..
                    } => index_of_name.get(name.as_str()).copied(),
                    Terminator::Call {
                        callee: Operand::FnRef { def, .. },
                        ..
                    } => index_of_def.get(def).copied(),
                    _ => None,
                })
                .collect();
            callees.sort_unstable();
            callees.dedup();
            callees
        })
        .collect();
    let frames: Vec<u64> = all_bodies
        .iter()
        .map(|body| frame_bytes(body, tcx))
        .collect();
    let mut checks: Vec<Option<StackCheck>> = all_bodies
        .iter()
        .zip(&frames)
        .map(|(body, frame)| {
            if *frame > LARGE_FRAME_BYTES || crate::lower::stack_check::calls_foreign_code(body) {
                Some(StackCheck::Wrapper)
            } else if direct.contains(&body.name) && !is_formatter(&body.name) {
                None
            } else {
                Some(StackCheck::InBody)
            }
        })
        .collect();
    // Bytes that may stack up from a body's entry before a check is passed,
    // its own frame included. Components come callees first.
    let mut unchecked = vec![0u64; all_bodies.len()];
    for component in gossamer_mir::uniqueness::strongly_connected_components(&edges) {
        let cyclic = component.len() > 1 || edges[component[0]].contains(&component[0]);
        for &index in &component {
            if cyclic && checks[index].is_none() {
                checks[index] = Some(StackCheck::InBody);
            }
            let below = edges[index]
                .iter()
                .map(|&callee| match checks[callee] {
                    // A wrapper's own frame holds its arguments only.
                    Some(StackCheck::Wrapper) => FRAME_OVERHEAD_BYTES,
                    // The frame is made before the check that follows it.
                    Some(StackCheck::InBody) => frames[callee],
                    None => unchecked[callee],
                })
                .max()
                .unwrap_or(0);
            unchecked[index] = frames[index] + below;
            if checks[index].is_none() && unchecked[index] > CHAIN_BYTES {
                checks[index] = Some(StackCheck::InBody);
            }
        }
    }
    all_bodies
        .iter()
        .zip(checks)
        .filter_map(|(body, check)| check.map(|check| (body.name.clone(), check)))
        .collect()
}

/// Whether a body named `name` is a type's `to_string` or `fmt`. The lowerer
/// finds a formatter by that name and hands its address to the runtime, which
/// calls it for each element of a collection it renders, so a value that
/// nests re-enters it without a direct call (see
/// `Lowerer::adt_debug_fmt_symbol`).
fn is_formatter(name: &str) -> bool {
    let base = name.split("$mono$").next().unwrap_or(name);
    matches!(base.rsplit("::").next(), Some("to_string" | "fmt")) && base.contains("::")
}

/// An estimate of the bytes `body`'s frame takes: a slot for every local,
/// which the optimizer mostly keeps in registers, so the estimate errs high.
fn frame_bytes(body: &Body, tcx: &TyCtxt) -> u64 {
    let locals: u64 = body
        .locals
        .iter()
        .map(|local| 8 * u64::from(crate::ty::slot_count(tcx, local.ty).unwrap_or(1).max(1)))
        .sum();
    locals + FRAME_OVERHEAD_BYTES
}
