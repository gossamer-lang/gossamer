/// Hands each whole-element store into a vector of owned-children elements
/// the element type's slot layout, so the store reads the children it gives
/// back and takes from that static blob rather than from the vector's side
/// record. The blob is the one the vector was tagged with when it was built,
/// registered under the element type's symbol.
pub(crate) fn pass_slot_layouts_to_stores(body: &mut Body, tcx: &TyCtxt) {
    for bi in 0..body.blocks.len() {
        let Terminator::Call { callee, args, .. } = &body.blocks[bi].terminator else {
            continue;
        };
        if !matches!(callee, Operand::Const(ConstValue::Str(name)) if name == "gos_rt_vec_set_slots")
            || args.len() != 3
        {
            continue;
        }
        let Some(symbol) = slot_layout_of(body, tcx, &args[0]) else {
            continue;
        };
        if let Terminator::Call { callee, args, .. } = &mut body.blocks[bi].terminator {
            *callee = Operand::Const(ConstValue::Str("gos_rt_vec_set_slots_owned".to_string()));
            args.push(Operand::Const(ConstValue::Str(symbol)));
        }
    }
}

/// The registered slot-children layout of the element type of the vector
/// `op` names.
fn slot_layout_of(body: &Body, tcx: &TyCtxt, op: &Operand) -> Option<String> {
    let Operand::Copy(place) = op else {
        return None;
    };
    let mut ty = crate::uniqueness::place_ty(tcx, body, place)?;
    while let gossamer_types::TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    let (gossamer_types::TyKind::Vec(elem) | gossamer_types::TyKind::Slice(elem)) = tcx.kind_of(ty)
    else {
        return None;
    };
    let symbol = crate::lower::helpers::slot_children_symbol(*elem);
    tcx.rc_meta(&symbol).is_some().then_some(symbol)
}
