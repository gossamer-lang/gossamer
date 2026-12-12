//! Pretty-printer used by diagnostics to render interned types in a
//! way that matches the SPEC's surface syntax.

#![forbid(unsafe_code)]

use std::fmt::Write;

use crate::context::TyCtxt;
use crate::subst::{GenericArg, Substs};
use crate::traits::TraitRef;
use crate::ty::{FnSig, Ty, TyKind};

/// The name a rendered type is declared under: the last `::` segment of its
/// path, without its type arguments (`collections::Map<i64, sync::MutexCell<i64>>`
/// is `Map`). A `::` inside the arguments names an argument, not the type.
#[must_use]
pub fn declared_name(rendered: &str) -> &str {
    let path = rendered.split('<').next().unwrap_or(rendered);
    path.rsplit("::").next().unwrap_or(path).trim()
}

/// Renders `ty` as a human-readable string. Handles that are not owned
/// by `tcx` render as `<ty:?>`.
#[must_use]
pub fn render_ty(tcx: &TyCtxt, ty: Ty) -> String {
    let mut out = String::new();
    write_ty(tcx, ty, &mut out);
    out
}

/// `ty` written by the names its declarations carry, so the same type prints
/// alike in every program that contains it, or `None` when the rendering
/// would carry a number this program's interning or resolution chose (an
/// unnamed definition, a closure, an inference variable).
#[must_use]
pub fn stable_type_name(tcx: &TyCtxt, ty: Ty) -> Option<String> {
    let text = render_ty(tcx, ty);
    let numbered = text.contains('#')
        || text.contains('?')
        || text.contains("<ty:")
        || text.contains("<error>");
    (!numbered).then_some(text)
}

/// The name a user writes for a type: a stdlib type the parser injects as
/// `__gos_<module>_<Type>` is `module::Type`, and every other name is itself.
#[must_use]
pub fn public_type_name(name: &str) -> std::borrow::Cow<'_, str> {
    // The notifier's handle type is registered under its bare name, which the
    // compiled tiers dispatch on.
    if name == "Notifier" {
        return std::borrow::Cow::Borrowed("os::signal::Notifier");
    }
    let Some(rest) = name.strip_prefix("__gos_") else {
        return std::borrow::Cow::Borrowed(name);
    };
    // C type names are lowercase, so the split below cannot find them.
    if let Some(c_type) = rest.strip_prefix("ffi_c_") {
        return std::borrow::Cow::Owned(format!("ffi::c_{c_type}"));
    }
    let split = rest
        .char_indices()
        .find(|&(i, c)| c == '_' && rest[i + 1..].starts_with(|n: char| n.is_ascii_uppercase()));
    match split {
        Some((i, _)) if i > 0 => {
            std::borrow::Cow::Owned(format!("{}::{}", &rest[..i], &rest[i + 1..]))
        }
        _ => std::borrow::Cow::Borrowed(name),
    }
}

/// Renders a type for user-facing output without exposing compiler inference
/// variable identifiers or the injected names of stdlib types.
#[must_use]
pub fn render_public_ty(tcx: &TyCtxt, ty: Ty) -> String {
    render_ty(tcx, ty)
        .split_inclusive(|c: char| !c.is_ascii_alphanumeric() && c != '?' && c != '_')
        .map(|part| {
            if part.starts_with('?')
                && part
                    .trim_end_matches(|c: char| !c.is_ascii_alphanumeric())
                    .get(1..)
                    .is_some_and(|digits| {
                        !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
                    })
            {
                let suffix = part.trim_start_matches(|c: char| c == '?' || c.is_ascii_digit());
                format!("_{suffix}")
            } else {
                let word = part.trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
                format!("{}{}", public_type_name(word), &part[word.len()..])
            }
        })
        .collect()
}

fn write_ty(tcx: &TyCtxt, ty: Ty, out: &mut String) {
    let Some(kind) = tcx.kind(ty) else {
        let _ = write!(out, "<ty:{}>", ty.as_u32());
        return;
    };
    write_kind(tcx, kind, out);
}

fn write_kind(tcx: &TyCtxt, kind: &TyKind, out: &mut String) {
    match kind {
        TyKind::Bool => out.push_str("bool"),
        TyKind::Char => out.push_str("char"),
        TyKind::String => out.push_str("String"),
        TyKind::Int(int) => out.push_str(int.as_str()),
        TyKind::Float(float) => out.push_str(float.as_str()),
        TyKind::Unit => out.push_str("()"),
        TyKind::Never => out.push('!'),
        TyKind::Tuple(parts) => write_tuple(tcx, parts, out),
        TyKind::Array { elem, len } => write_array(tcx, *elem, *len, out),
        TyKind::Simd { elem, lanes } => write_simd(tcx, *elem, *lanes, out),
        TyKind::Slice(elem) => write_slice(tcx, *elem, out),
        TyKind::Vec(elem) => write_named(tcx, "Vec", &[*elem], out),
        TyKind::Iterator(elem) => write_named(tcx, "Iterator", &[*elem], out),
        TyKind::Range(elem) => write_named(tcx, "Range", &[*elem], out),
        TyKind::HashMap {
            key,
            value,
            ordered,
        } => {
            let name = if *ordered { "BTreeMap" } else { "Map" };
            write_named(tcx, name, &[*key, *value], out);
        }
        TyKind::Sender(elem) => write_named(tcx, "Sender", &[*elem], out),
        TyKind::Receiver(elem) => write_named(tcx, "Receiver", &[*elem], out),
        TyKind::JoinHandle(elem) => write_named(tcx, "JoinHandle", &[*elem], out),
        TyKind::Duration => out.push_str("time::Duration"),
        TyKind::Instant => out.push_str("time::Instant"),
        TyKind::JsonValue => out.push_str("json::Value"),
        TyKind::DynValue => out.push_str("DynValue"),
        TyKind::DynError => out.push_str("errors::Error"),
        TyKind::Ref { mutability, inner } => {
            out.push_str(mutability.prefix());
            write_ty(tcx, *inner, out);
        }
        TyKind::FnPtr(sig) => write_fn_ptr(tcx, sig, "fn", out),
        TyKind::FnTrait(sig) => write_fn_ptr(tcx, sig, "Fn", out),
        TyKind::FnDef { def, substs } => write_def("fn", tcx, def.local, substs, out),
        TyKind::Closure { def, .. } => {
            let _ = write!(out, "<closure #{}>", def.local);
        }
        TyKind::Adt { def, substs } => write_def("adt", tcx, def.local, substs, out),
        TyKind::Alias { def, substs } => write_def("alias", tcx, def.local, substs, out),
        // A nominal alias is its own type, so it prints under its own
        // name. Falling back to the representation would make the two
        // sides of a mismatch read identically.
        TyKind::Nominal { def, repr } => {
            if let Some(name) = tcx.def_name(*def) {
                out.push_str(name);
            } else {
                write_ty(tcx, *repr, out);
            }
        }
        TyKind::Dyn(trait_ref) => write_dyn(tcx, trait_ref, out),
        TyKind::Var(vid) => {
            let _ = write!(out, "?{}", vid.as_u32());
        }
        TyKind::Param { name, .. } => out.push_str(name),
        TyKind::Projection { base, name, .. } => {
            write_ty(tcx, *base, out);
            out.push_str("::");
            out.push_str(name);
        }
        TyKind::Error => out.push_str("<error>"),
    }
}

fn write_tuple(tcx: &TyCtxt, parts: &[Ty], out: &mut String) {
    out.push('(');
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_ty(tcx, *part, out);
    }
    if parts.len() == 1 {
        out.push(',');
    }
    out.push(')');
}

fn write_array(tcx: &TyCtxt, elem: Ty, len: crate::ArrayLen, out: &mut String) {
    out.push('[');
    write_ty(tcx, elem, out);
    match len {
        crate::ArrayLen::Concrete(n) => {
            let _ = write!(out, "; {n}]");
        }
        crate::ArrayLen::Param(idx) => {
            let _ = write!(out, "; N{}]", idx.as_u32());
        }
    }
}

fn write_simd(tcx: &TyCtxt, elem: Ty, lanes: crate::ArrayLen, out: &mut String) {
    let count = match lanes {
        crate::ArrayLen::Concrete(n) => n.to_string(),
        crate::ArrayLen::Param(idx) => format!("N{}", idx.as_u32()),
    };
    if matches!(tcx.kind(elem), Some(TyKind::Bool)) {
        let _ = write!(out, "Mask<{count}>");
        return;
    }
    out.push_str("Simd<");
    write_ty(tcx, elem, out);
    let _ = write!(out, ", {count}>");
}

fn write_slice(tcx: &TyCtxt, elem: Ty, out: &mut String) {
    out.push('[');
    write_ty(tcx, elem, out);
    out.push(']');
}

fn write_named(tcx: &TyCtxt, name: &str, args: &[Ty], out: &mut String) {
    out.push_str(name);
    out.push('<');
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_ty(tcx, *arg, out);
    }
    out.push('>');
}

fn write_fn_ptr(tcx: &TyCtxt, sig: &FnSig, prefix: &str, out: &mut String) {
    out.push_str(prefix);
    out.push('(');
    for (i, input) in sig.inputs.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_ty(tcx, *input, out);
    }
    out.push(')');
    if !matches!(tcx.kind(sig.output), Some(TyKind::Unit)) {
        out.push_str(" -> ");
        write_ty(tcx, sig.output, out);
    }
}

fn write_def(prefix: &str, tcx: &TyCtxt, local: u32, substs: &Substs, out: &mut String) {
    let def = gossamer_resolve::DefId::local(local);
    if let Some(name) = tcx.def_name(def) {
        out.push_str(name);
    } else {
        let _ = write!(out, "{prefix}#{local}");
    }
    if !substs.is_empty() {
        write_substs(tcx, substs, out);
    }
}

fn write_substs(tcx: &TyCtxt, substs: &Substs, out: &mut String) {
    out.push('<');
    for (i, arg) in substs.as_slice().iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        match arg {
            GenericArg::Type(ty) => write_ty(tcx, *ty, out),
            GenericArg::Const(value) => {
                let _ = write!(out, "{value}");
            }
            GenericArg::ConstParam(idx) => {
                let _ = write!(out, "N{}", idx.0);
            }
        }
    }
    out.push('>');
}

fn write_dyn(tcx: &TyCtxt, trait_ref: &TraitRef, out: &mut String) {
    let _ = write!(out, "dyn trait#{}", trait_ref.def.local);
    if !trait_ref.substs.is_empty() {
        write_substs(tcx, &trait_ref.substs, out);
    }
}

/// The name an `impl` block for `ty` registers its functions under, which is
/// what a call resolved through a type parameter has to spell.
///
/// A trait is implementable for a primitive as much as for a declared type,
/// and such an impl keys its functions by the primitive's spelling. A
/// container or structural type carries the shape its receiver is dispatched
/// by rather than a spelling of its own: every tuple is reached as a tuple, and
/// an array shares its representation with a `Vec`.
#[must_use]
pub fn impl_owner_name(tcx: &TyCtxt, ty: Ty) -> Option<String> {
    match tcx.kind_of(ty).clone() {
        TyKind::Adt { def, .. } => tcx.def_name(def).map(str::to_string),
        TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::String => {
            Some(render_ty(tcx, ty))
        }
        TyKind::Vec(_) => Some("Vec".to_string()),
        TyKind::Tuple(_) => structural_impl_owner(tcx, ty),
        TyKind::HashMap { ordered, .. } => {
            Some(if ordered { "BTreeMap" } else { "Map" }.to_string())
        }
        _ => None,
    }
}

/// The function answering `typeInfo` for `ty`, a struct or enum the program
/// declares without type parameters, or `None` for any other type.
#[must_use]
pub fn type_info_symbol(tcx: &TyCtxt, ty: Ty) -> Option<String> {
    let TyKind::Adt { def, substs } = tcx.kind_of(ty) else {
        return None;
    };
    if !substs.types().is_empty() {
        return None;
    }
    let qualified = tcx.def_name(*def)?;
    let mut segments: Vec<String> = qualified.split("::").map(str::to_string).collect();
    let name = segments.pop()?;
    Some(gossamer_ast::common::type_info_fn_symbol(&segments, &name))
}

/// The name an `impl` block on a built-in type registers its methods under,
/// and a call on a receiver of that type looks them up by. One spelling per
/// type, whatever path the program wrote it with (`time::Duration`, or
/// `Duration` after a `use`).
#[must_use]
pub fn builtin_impl_owner(tcx: &TyCtxt, ty: Ty) -> Option<&'static str> {
    Some(match tcx.kind(ty)? {
        TyKind::String => "String",
        TyKind::Vec(_) => "Vec",
        TyKind::HashMap { ordered, .. } => {
            if *ordered {
                "BTreeMap"
            } else {
                "Map"
            }
        }
        TyKind::Bool => "bool",
        TyKind::Char => "char",
        TyKind::Int(int) => int.as_str(),
        TyKind::Float(float) => float.as_str(),
        TyKind::Duration => "time::Duration",
        TyKind::Instant => "time::Instant",
        TyKind::JsonValue => "json::Value",
        TyKind::DynValue => "DynValue",
        TyKind::DynError => "errors::Error",
        _ => return None,
    })
}

/// The name an `impl` block for a structural type registers its methods under.
///
/// A tuple has no path to name it by, so it is named by the arity every tier
/// identifies a receiver of it by: the bytecode VM does not specialise a
/// generic, so a method reached through a type parameter is dispatched there on
/// the value in hand, and that value carries its arity. Two tuple `impl` blocks
/// of one arity are the same block to such a dispatch and are reported as
/// conflicting rather than resolved by guess.
///
/// An array and a slice have no name here. A fixed array is stored inline on
/// the compiled tiers and behind a handle on the bytecode VM, so no one name
/// identifies a receiver of one on every tier; a sequence method is written on
/// `Vec` instead.
#[must_use]
pub fn structural_impl_owner(tcx: &TyCtxt, ty: Ty) -> Option<String> {
    match tcx.kind_of(ty) {
        TyKind::Tuple(parts) => Some(format!("tuple_{}", parts.len())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::public_type_name;

    #[test]
    fn injected_stdlib_types_render_under_their_module() {
        assert_eq!(public_type_name("__gos_time_Time"), "time::Time");
        assert_eq!(public_type_name("__gos_time_CivilTime"), "time::CivilTime");
        assert_eq!(public_type_name("__gos_x509_CertInfo"), "x509::CertInfo");
        assert_eq!(public_type_name("Point"), "Point");
        assert_eq!(public_type_name("__gos_eta0"), "__gos_eta0");
    }
}
