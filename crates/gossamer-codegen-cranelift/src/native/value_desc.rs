//! Rendering descriptors for values the flat print paths cannot render: the
//! byte encoding `gos_rt_tuple_format_desc` walks, which the LLVM tier emits
//! for the same shapes.

use gossamer_types::{FloatTy, IntTy, Ty, TyCtxt, TyKind};

use super::type_slot_count;

/// A rendering descriptor and the formatters its `DESC_ADT` entries name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ValueDesc {
    /// The descriptor bytes, after the formatter table.
    pub bytes: Vec<u8>,
    /// For each formatter index, the names the program may have declared
    /// that formatter under: the type's module path, then its bare name.
    pub fns: Vec<Vec<String>>,
}

/// The descriptor that renders a value of `ty` through `method` (`fmt` for
/// `{:?}`, `to_string` for `{}`), or `None` for a shape no descriptor covers.
pub(crate) fn value_descriptor(tcx: &TyCtxt, ty: Ty, method: &str) -> Option<ValueDesc> {
    let mut fns = Vec::new();
    let bytes = descriptor_into(tcx, ty, &mut fns, method)?;
    Some(ValueDesc { bytes, fns })
}

fn peel(tcx: &TyCtxt, mut ty: Ty) -> Ty {
    loop {
        match tcx.kind_of(ty) {
            TyKind::Ref { inner, .. } => ty = *inner,
            TyKind::Nominal { repr, .. } => ty = *repr,
            _ => return ty,
        }
    }
}

fn descriptor_into(
    tcx: &TyCtxt,
    ty: Ty,
    fns: &mut Vec<Vec<String>>,
    method: &str,
) -> Option<Vec<u8>> {
    let ty = peel(tcx, ty);
    if matches!(tcx.kind_of(ty), TyKind::Tuple(_))
        && let Some(desc) = tcx.packed_scalar_desc(ty)
    {
        return Some(desc);
    }
    match tcx.kind_of(ty).clone() {
        TyKind::Tuple(elems) => {
            if elems.is_empty() || elems.len() > usize::from(u8::MAX) {
                return None;
            }
            let mut out = vec![gossamer_abi::TUPLE_TAG_NESTED, elems.len() as u8];
            for e in &elems {
                out.extend(descriptor_into(tcx, *e, fns, method)?);
            }
            Some(out)
        }
        TyKind::Vec(elem) | TyKind::Slice(elem) => {
            let mut out = vec![gossamer_abi::DESC_VEC];
            out.extend(descriptor_into(tcx, elem, fns, method)?);
            Some(out)
        }
        // A fixed array is a run of its elements' slots, so the descriptor
        // carries the count and one element's span beside the element's own.
        TyKind::Array { elem, len } => {
            let count = u16::try_from(len.to_usize()).ok()?;
            let span = u16::try_from(type_slot_count(tcx, elem).max(1)).ok()?;
            let mut out = vec![gossamer_abi::DESC_ARRAY];
            out.extend(count.to_le_bytes());
            out.extend(span.to_le_bytes());
            out.extend(descriptor_into(tcx, elem, fns, method)?);
            Some(out)
        }
        TyKind::HashMap { key, value, .. } => {
            let mut out = vec![gossamer_abi::DESC_MAP];
            out.extend(descriptor_into(tcx, key, fns, method)?);
            out.extend(descriptor_into(tcx, value, fns, method)?);
            Some(out)
        }
        TyKind::Adt { def, substs } if def.local == u32::MAX - 7 || def.local == u32::MAX - 18 => {
            let ordered = u8::from(def.local == u32::MAX - 18);
            let elem = peel(tcx, *substs.types().first()?);
            match tcx.kind_of(elem) {
                // Bit 1 of the flag byte marks elements declared `u64` /
                // `usize`, which render and order unsigned.
                TyKind::Int(IntTy::U64 | IntTy::Usize) => {
                    Some(vec![gossamer_abi::DESC_SET_I64, ordered | 2])
                }
                TyKind::Int(int) if !int.is_wide() => {
                    Some(vec![gossamer_abi::DESC_SET_I64, ordered])
                }
                TyKind::String => Some(vec![gossamer_abi::DESC_SET_STR, ordered]),
                kind => {
                    let stored = match kind {
                        TyKind::Bool | TyKind::Char | TyKind::Float(_) => {
                            gossamer_abi::set_storage::WORD
                        }
                        _ if tcx.is_rc_managed(elem) => gossamer_abi::set_storage::NODE,
                        _ => gossamer_abi::set_storage::SLOTS,
                    };
                    let mut out = vec![gossamer_abi::DESC_SET, stored];
                    out.extend(descriptor_into(tcx, elem, fns, method)?);
                    Some(out)
                }
            }
        }
        // A `Result` / `Option` arm is read through its payload word, so the
        // walk needs each arm's own descriptor.
        TyKind::Adt { def, substs } if def.local == u32::MAX || def.local == u32::MAX - 1 => {
            let is_option = def.local == u32::MAX - 1;
            let tys = substs.types();
            let mut out = vec![if is_option {
                gossamer_abi::DESC_OPTION
            } else {
                gossamer_abi::DESC_RESULT
            }];
            out.extend(arm_descriptor_into(tcx, *tys.first()?, fns, method)?);
            if !is_option {
                out.extend(arm_descriptor_into(tcx, *tys.get(1)?, fns, method)?);
            }
            Some(out)
        }
        // A `Deque` / `Queue` / `Stack` / heap keeps its elements in the
        // runtime, so the descriptor names the container and its element.
        TyKind::Adt { def, substs } if matches!(u32::MAX - def.local, 19 | 28 | 30 | 31 | 32) => {
            let which = u8::try_from(u32::MAX - def.local).ok()?;
            let elem = *substs.types().first()?;
            let mut out = vec![gossamer_abi::DESC_CONTAINER, which];
            out.extend(descriptor_into(tcx, elem, fns, method)?);
            Some(out)
        }
        TyKind::DynError => Some(vec![gossamer_abi::DESC_ERROR]),
        TyKind::JsonValue => Some(vec![gossamer_abi::DESC_JSON]),
        TyKind::Adt { .. } if tcx.frozen_payload(ty).is_some() => {
            let mut out = vec![gossamer_abi::DESC_FROZEN];
            out.extend(descriptor_into(tcx, tcx.frozen_payload(ty)?, fns, method)?);
            Some(out)
        }
        // A program's struct or enum renders through the formatter a bare
        // print of it calls, reached by index through the formatter table.
        _ => {
            if let Some(tag) = leaf_tag(tcx, ty) {
                return Some(vec![tag]);
            }
            let names = adt_fmt_names(tcx, ty, method)?;
            let idx = fns.iter().position(|n| *n == names).unwrap_or_else(|| {
                fns.push(names);
                fns.len() - 1
            });
            let idx = u8::try_from(idx).ok()?;
            Some(vec![
                gossamer_abi::DESC_ADT,
                idx,
                u8::from(adt_fmt_takes_slot_address(tcx, ty)),
                u8::try_from(type_slot_count(tcx, ty).max(1)).ok()?,
            ])
        }
    }
}

/// [`descriptor_into`] for one arm of an `Option` or a `Result`. An arm the
/// inference never constrained holds no value any program built, so it reads
/// as the plain word its slot holds.
fn arm_descriptor_into(
    tcx: &TyCtxt,
    ty: Ty,
    fns: &mut Vec<Vec<String>>,
    method: &str,
) -> Option<Vec<u8>> {
    match tcx.kind_of(peel(tcx, ty)) {
        TyKind::Var(_) => Some(vec![0]),
        _ => descriptor_into(tcx, ty, fns, method),
    }
}

/// The one-byte tag of a scalar, a `String`, a `Vec` of signed words, or a
/// map the flat formatter renders, as the tuple tag stream spells it.
fn leaf_tag(tcx: &TyCtxt, ty: Ty) -> Option<u8> {
    match tcx.kind_of(peel(tcx, ty)) {
        // A `u64` / `usize` slot spans the whole unsigned range.
        TyKind::Int(IntTy::U64 | IntTy::Usize) => Some(1),
        TyKind::Int(IntTy::I128) => Some(gossamer_abi::TUPLE_TAG_I128),
        TyKind::Int(IntTy::U128) => Some(gossamer_abi::TUPLE_TAG_U128),
        // Every other integer's slot holds its value widened to a word.
        TyKind::Int(_) | TyKind::Duration | TyKind::Instant => Some(0),
        TyKind::Unit => Some(gossamer_abi::TUPLE_TAG_UNIT),
        TyKind::Float(FloatTy::F32) => Some(gossamer_abi::TUPLE_TAG_F32),
        TyKind::Float(_) => Some(2),
        TyKind::Bool => Some(3),
        TyKind::Char => Some(4),
        TyKind::String => Some(5),
        TyKind::Vec(inner) | TyKind::Slice(inner) if signed_word_int(tcx, *inner) => Some(6),
        // The tag-7 formatter reads every integer word signed, so a map with
        // a `u64` / `usize` key or value takes its descriptor instead.
        TyKind::HashMap { key, value, .. }
            if map_kv_flat(tcx, *key)
                && map_kv_flat(tcx, *value)
                && ![*key, *value].iter().any(|t| {
                    matches!(
                        tcx.kind_of(peel(tcx, *t)),
                        TyKind::Int(IntTy::U64 | IntTy::Usize)
                    )
                }) =>
        {
            Some(7)
        }
        _ => None,
    }
}

/// Whether `ty` is an integer whose slot word reads as its own signed value.
fn signed_word_int(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(tcx.kind_of(peel(tcx, ty)), TyKind::Int(int)
        if !matches!(int, IntTy::U64 | IntTy::Usize) && !int.is_wide())
}

/// Whether the flat map formatter renders a key or value of `ty` from its
/// live storage: an integer or a `String`.
fn map_kv_flat(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(tcx.kind_of(peel(tcx, ty)), TyKind::Int(int) if !int.is_wide())
        || matches!(tcx.kind_of(peel(tcx, ty)), TyKind::String)
}

/// The names a program struct or enum's formatter for `method` may be
/// declared under: its module path, then its bare name, each with a generic
/// instance's argument suffix.
fn adt_fmt_names(tcx: &TyCtxt, ty: Ty, method: &str) -> Option<Vec<String>> {
    let ty = peel(tcx, ty);
    let TyKind::Adt { substs, .. } = tcx.kind_of(ty) else {
        return None;
    };
    let rendered = gossamer_types::printer::render_ty(tcx, ty);
    let path = rendered.split('<').next().unwrap_or(&rendered);
    let bare = path.rsplit("::").next().unwrap_or(path);
    if bare.starts_with("adt#") {
        return None;
    }
    let mut names: Vec<String> = [format!("{path}::{method}"), format!("{bare}::{method}")]
        .into_iter()
        .flat_map(|base| gossamer_mir::method_instance_names(base, substs))
        .collect();
    names.dedup();
    Some(names)
}

/// Whether `ty`'s formatter receives the address of the value's slots (a
/// struct, or an enum stored flat) rather than its one word.
fn adt_fmt_takes_slot_address(tcx: &TyCtxt, ty: Ty) -> bool {
    match tcx.kind_of(peel(tcx, ty)) {
        TyKind::Adt { def, .. } => {
            tcx.enum_variant_tys(*def).is_none() || tcx.is_flat_enum_def(def.local)
        }
        _ => false,
    }
}
