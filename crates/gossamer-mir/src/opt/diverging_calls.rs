/// Ends each block at a call whose answer is `!`: such a call never returns,
/// so it has no continuation. A block only that continuation reached is then
/// reached by nothing, and is emptied to `Unreachable` in place, so no pass
/// reads a value the call could never have answered.
pub(crate) fn end_diverging_calls(body: &mut Body, tcx: &TyCtxt) {
    let mut changed = false;
    for block in &mut body.blocks {
        if let Terminator::Call {
            destination,
            target: target @ Some(_),
            ..
        } = &mut block.terminator
            && destination.projection.is_empty()
            && matches!(
                tcx.kind_of(body.locals[destination.local.0 as usize].ty),
                TyKind::Never
            )
        {
            *target = None;
            changed = true;
        }
    }
    if !changed {
        return;
    }
    let n = body.blocks.len();
    let mut reached = vec![false; n];
    let mut stack = vec![0usize];
    while let Some(b) = stack.pop() {
        if b >= n || reached[b] {
            continue;
        }
        reached[b] = true;
        stack.extend(successor_indices(&body.blocks[b].terminator));
    }
    for (block, reached) in body.blocks.iter_mut().zip(reached) {
        if !reached {
            block.stmts.clear();
            block.terminator = Terminator::Unreachable;
        }
    }
}
