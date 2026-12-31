//! Counted loops LLVM is asked to unroll in full.
//!
//! A `for` over a short constant range that fills or reads a local array one
//! element a pass keeps the array in memory until the loop is unrolled: only
//! then is each element a value of its own, which a vector built from them
//! takes from registers. LLVM unrolls such a loop unasked while its estimate
//! of the body stays small; the mark keeps the choice from resting on that
//! estimate.
//!
//! A marked loop is unrolled whatever it holds by then, so only a loop whose
//! size its own statements give is marked: one that calls a function LLVM
//! can inline is left to LLVM's estimate.
#![forbid(unsafe_code)]
use std::collections::{HashMap, HashSet};

use gossamer_mir::{
    BasicBlock, BinOp, BlockId, Body, ConstValue, Local, Operand, Rvalue, StatementKind, Terminator,
};

/// The most passes a marked loop makes: the most lanes a vector has.
const MOST_PASSES: i128 = 16;

/// The most statements a marked loop grows to once unrolled, so a long body
/// is not repeated for the sake of a short count.
const MOST_UNROLLED_STATEMENTS: usize = 1024;

/// One loop that counts a local up by one to a constant bound.
struct Counted {
    latch: BlockId,
    header: BlockId,
    passes: usize,
    inside: HashSet<BlockId>,
}

/// The latch blocks of the loops to unroll in full: loops that count one
/// local up by one to a constant bound at most [`MOST_PASSES`] away, hold no
/// loop but others of that kind, and stay within
/// [`MOST_UNROLLED_STATEMENTS`] once they and the loops inside them are
/// unrolled.
pub(crate) fn full_unroll_latches(body: &Body) -> HashSet<u32> {
    let mut facts: Option<Facts> = None;
    let mut counted = Vec::new();
    for latch in &body.blocks {
        let Terminator::Goto { target: header } = latch.terminator else {
            continue;
        };
        let Some(counter) = increment(latch) else {
            continue;
        };
        let Some(bound) = body
            .blocks
            .get(header.as_u32() as usize)
            .and_then(|block| bound_of(block, counter))
        else {
            continue;
        };
        let facts = facts.get_or_insert_with(|| Facts::of(body));
        let Some(passes) = facts.passes(counter, &bound) else {
            continue;
        };
        if !(2..=MOST_PASSES).contains(&passes) {
            continue;
        }
        counted.push(Counted {
            latch: latch.id,
            header,
            passes: usize::try_from(passes).unwrap_or(usize::MAX),
            inside: facts.loop_blocks(header, latch.id),
        });
    }
    let Some(facts) = facts else {
        return HashSet::new();
    };
    let closing: HashSet<(BlockId, BlockId)> = counted
        .iter()
        .map(|inner| (inner.latch, inner.header))
        .collect();
    counted
        .iter()
        .filter(|outer| {
            facts.only_counted_loops(body, outer, &closing)
                && !calls_past_the_runtime(body, outer)
                && unrolled_statements(body, outer, &counted) <= MOST_UNROLLED_STATEMENTS
        })
        .map(|outer| outer.latch.as_u32())
        .collect()
}

/// Whether `outer` calls anything but a runtime helper. LLVM may inline such
/// a callee into the loop, so the loop's statements no longer say how large a
/// pass is, and LLVM's own estimate, made after inlining, decides instead.
fn calls_past_the_runtime(body: &Body, outer: &Counted) -> bool {
    outer
        .inside
        .iter()
        .filter_map(|id| body.blocks.get(id.as_u32() as usize))
        .any(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                ..
            } => !name.starts_with("gos_rt_"),
            Terminator::Call { .. } => true,
            _ => false,
        })
}

/// How many statements `outer` holds once it and every counted loop inside
/// it are unrolled.
fn unrolled_statements(body: &Body, outer: &Counted, counted: &[Counted]) -> usize {
    outer
        .inside
        .iter()
        .filter_map(|id| body.blocks.get(id.as_u32() as usize))
        .map(|block| {
            let statements = 1 + block
                .stmts
                .iter()
                .filter(|stmt| !matches!(stmt.kind, StatementKind::Nop))
                .count();
            counted
                .iter()
                .filter(|inner| {
                    inner.inside.contains(&block.id) && inner.inside.is_subset(&outer.inside)
                })
                .fold(statements, |total, inner| {
                    total.saturating_mul(inner.passes)
                })
        })
        .fold(0, usize::saturating_add)
}

/// The local `latch` ends by adding one to, written in place or through a
/// temporary.
fn increment(latch: &BasicBlock) -> Option<Local> {
    let mut last = latch
        .stmts
        .iter()
        .rev()
        .filter(|stmt| !matches!(stmt.kind, StatementKind::Nop));
    let StatementKind::Assign { place, rvalue } = &last.next()?.kind else {
        return None;
    };
    if !place.projection.is_empty() {
        return None;
    }
    let counter = place.local;
    let sum = match rvalue {
        Rvalue::Use(Operand::Copy(temporary)) if temporary.projection.is_empty() => {
            match &last.next()?.kind {
                StatementKind::Assign { place, rvalue }
                    if place.projection.is_empty() && place.local == temporary.local =>
                {
                    rvalue
                }
                _ => return None,
            }
        }
        direct => direct,
    };
    match sum {
        Rvalue::BinaryOp {
            // The checked form, or the wrapping one a proven range leaves.
            op: BinOp::Add | BinOp::WrappingAdd,
            lhs: Operand::Copy(read),
            rhs: Operand::Const(ConstValue::Int(1)),
        } if read.projection.is_empty() && read.local == counter => Some(counter),
        _ => None,
    }
}

/// What `header` compares `counter` below to choose between the body and the
/// exit.
fn bound_of(header: &BasicBlock, counter: Local) -> Option<Operand> {
    let Terminator::SwitchInt {
        discriminant: Operand::Copy(tested),
        ..
    } = &header.terminator
    else {
        return None;
    };
    header.stmts.iter().find_map(|stmt| match &stmt.kind {
        StatementKind::Assign {
            place,
            rvalue:
                Rvalue::BinaryOp {
                    op: BinOp::Lt,
                    lhs: Operand::Copy(read),
                    rhs,
                },
        } if place == tested && read.projection.is_empty() && read.local == counter => {
            Some(rhs.clone())
        }
        _ => None,
    })
}

/// What a body's statements say about its locals and blocks.
struct Facts {
    /// Every write of a local: the constant it stores, or `None` for any
    /// other value.
    writes: HashMap<Local, Vec<Option<i128>>>,
    predecessors: HashMap<BlockId, Vec<BlockId>>,
}

impl Facts {
    fn of(body: &Body) -> Self {
        let mut writes: HashMap<Local, Vec<Option<i128>>> = HashMap::new();
        let mut predecessors: HashMap<BlockId, Vec<BlockId>> = HashMap::new();
        for block in &body.blocks {
            for stmt in &block.stmts {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                let constant = match rvalue {
                    Rvalue::Use(Operand::Const(ConstValue::Int(value)))
                        if place.projection.is_empty() =>
                    {
                        Some(*value)
                    }
                    _ => None,
                };
                writes.entry(place.local).or_default().push(constant);
                // A local whose address is taken changes through the address.
                if let Rvalue::Ref { place: taken, .. } = rvalue {
                    writes.entry(taken.local).or_default().push(None);
                }
            }
            if let Terminator::Call { destination, .. } = &block.terminator {
                writes.entry(destination.local).or_default().push(None);
            }
            for next in super::unwind::block_successors(&block.terminator) {
                predecessors.entry(next).or_default().push(block.id);
            }
        }
        Self {
            writes,
            predecessors,
        }
    }

    /// The one constant `local` ever holds, if it is written once.
    fn constant(&self, local: Local) -> Option<i128> {
        match self.writes.get(&local)?.as_slice() {
            [Some(value)] => Some(*value),
            _ => None,
        }
    }

    /// How many passes a loop makes that counts `counter` up to `bound`:
    /// known when the counter starts at a constant and changes only by the
    /// latch's increment.
    fn passes(&self, counter: Local, bound: &Operand) -> Option<i128> {
        let end = match bound {
            Operand::Const(ConstValue::Int(value)) => *value,
            Operand::Copy(place) if place.projection.is_empty() => self.constant(place.local)?,
            _ => return None,
        };
        let start = match self.writes.get(&counter)?.as_slice() {
            [Some(start), None] | [None, Some(start)] => *start,
            _ => return None,
        };
        end.checked_sub(start)
    }

    /// The blocks of the loop `latch` closes at `header`.
    fn loop_blocks(&self, header: BlockId, latch: BlockId) -> HashSet<BlockId> {
        let mut inside = HashSet::from([header, latch]);
        let mut pending = vec![latch];
        while let Some(block) = pending.pop() {
            if block == header {
                continue;
            }
            for &before in self.predecessors.get(&block).into_iter().flatten() {
                if inside.insert(before) {
                    pending.push(before);
                }
            }
        }
        inside
    }

    /// Whether every loop inside `outer` is a counted one. With the edges
    /// that close counted loops left out, the blocks are then in no cycle:
    /// each is done once every block it continues in is done.
    fn only_counted_loops(
        &self,
        body: &Body,
        outer: &Counted,
        closing: &HashSet<(BlockId, BlockId)>,
    ) -> bool {
        let mut waiting: HashMap<BlockId, usize> = HashMap::new();
        let mut done = Vec::new();
        for &id in &outer.inside {
            let Some(block) = body.blocks.get(id.as_u32() as usize) else {
                return false;
            };
            let continues = super::unwind::block_successors(&block.terminator)
                .into_iter()
                .filter(|next| outer.inside.contains(next) && !closing.contains(&(id, *next)))
                .count();
            if continues == 0 {
                done.push(id);
            } else {
                waiting.insert(id, continues);
            }
        }
        let mut finished = 0usize;
        while let Some(block) = done.pop() {
            finished += 1;
            for &before in self.predecessors.get(&block).into_iter().flatten() {
                if closing.contains(&(before, block)) {
                    continue;
                }
                if let Some(left) = waiting.get_mut(&before) {
                    *left -= 1;
                    if *left == 0 {
                        waiting.remove(&before);
                        done.push(before);
                    }
                }
            }
        }
        finished == outer.inside.len()
    }
}
