//! Render, ordering, and JSON descriptors: the static type facts a value-only renderer needs.

use super::uint_desc;

/// The render descriptor for `ty`, or `None` when every value of that
/// type renders the way it always has.
///
/// The descriptor is what carries a static type into a renderer that
/// only sees values: a `Vec` and a fixed array share one runtime
/// representation, and a `u64` and an `i64` share one slot, so the
/// spelling and the signedness are knowable only from here. One
/// builder serves the bytecode compiler's format sites and the REPL,
/// so a value reads the same in both.
#[must_use]
pub fn render_descriptor(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> Option<String> {
    descriptor_of(tcx, ty, Walk::Render)
}

/// [`render_descriptor`] for a value with a type inside it that renders
/// itself. `method_of` names the function that renders a type, and each such
/// position records it beside the type's plain descriptor.
pub(crate) fn method_render_descriptor(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
    method_of: MethodOf<'_>,
) -> Option<String> {
    descriptor_of(tcx, ty, Walk::Methods(method_of))
}

/// The global name of the function that renders a type, for the types with one.
pub(crate) type MethodOf<'a> = &'a dyn Fn(gossamer_types::Ty) -> Option<String>;

/// The ordering descriptor for `ty`: where the type declared an integer `u64`
/// / `usize`, whose bits order unsigned, at any depth - sequence elements,
/// tuple and struct fields, carrier payloads. `None` when it declared none,
/// so every value of the type orders as the signed words the VM compares.
///
/// The shape is the render descriptor's: [`uint_leaves`](super::uint_leaves) walks a value
/// alongside it, and the re-boxed copy is what an ordering compares.
#[must_use]
pub fn ordering_descriptor(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> Option<String> {
    let mut out = Vec::new();
    Builder::new(tcx, &mut out, Walk::Ordering).push(ty, 0, &[]);
    out.contains(&uint_desc::UINT)
        .then(|| out.iter().map(|b| *b as char).collect())
}

/// The descriptor a walk over the map or set of type `ty` takes to visit its
/// keys in order: [`ordering_descriptor`] with a map's values left
/// undescribed, so the copy the walk answers holds them as they are. `None`
/// when no key declared a `u64` / `usize`.
#[must_use]
pub fn keyed_walk_descriptor(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<String> {
    let mut out = Vec::new();
    Builder::new(tcx, &mut out, Walk::Keyed).push(ty, 0, &[]);
    out.contains(&uint_desc::UINT)
        .then(|| out.iter().map(|b| *b as char).collect())
}

/// [`render_descriptor`] that also describes a struct's fields, for a
/// value the REPL renders from the value alone rather than through the
/// `to_string` a program's format site calls.
#[must_use]
pub fn repl_render_descriptor(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<String> {
    descriptor_of(tcx, ty, Walk::Repl)
}

/// [`render_descriptor`] for a value encoded as JSON text. The encoder reads
/// a struct's fields from the value rather than through a synthesized
/// `to_string`, so every field is described, as the REPL describes them.
#[must_use]
pub fn json_descriptor(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> Option<String> {
    descriptor_of(tcx, ty, Walk::Repl)
}

fn descriptor_of(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
    walk: Walk<'_>,
) -> Option<String> {
    let mut out = Vec::new();
    Builder::new(tcx, &mut out, walk).push(ty, 0, &[]);
    if !out.iter().any(|b| describes_something(*b)) {
        return None;
    }
    // Tags and counts are ASCII, and a method's name is the text it was.
    String::from_utf8(out).ok()
}

/// [`render_descriptor`] for a sequence whose ELEMENTS are rendered
/// while the sequence itself is not - what `xs.join(sep)` builds, since
/// the separator replaces the brackets. The outer `Vec` tag becomes the
/// bare-sequence one; every nested descriptor is unchanged.
#[must_use]
pub fn element_render_descriptor(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<String> {
    let mut out = Vec::new();
    Builder::new(tcx, &mut out, Walk::Render).push(ty, 0, &[]);
    if out.first() != Some(&uint_desc::VEC) {
        return None;
    }
    out[0] = uint_desc::SEQ;
    if !out.iter().any(|b| describes_something(*b)) {
        return None;
    }
    // Tags and counts are ASCII, and a method's name is the text it was.
    String::from_utf8(out).ok()
}

/// `len` as the one ASCII byte a descriptor counts fields with.
fn desc_count(len: usize) -> Option<u8> {
    u8::try_from(len).ok().filter(u8::is_ascii)
}

/// `ty` with every reference peeled.
fn peel_refs(tcx: &gossamer_types::TyCtxt, mut ty: gossamer_types::Ty) -> gossamer_types::Ty {
    while let Some(gossamer_types::TyKind::Ref { inner, .. }) = tcx.kind(ty) {
        ty = *inner;
    }
    ty
}

fn is_unsigned64(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> bool {
    matches!(
        tcx.kind(peel_refs(tcx, ty)),
        Some(gossamer_types::TyKind::Int(
            gossamer_types::IntTy::U64 | gossamer_types::IntTy::Usize
        ))
    )
}

/// A descriptor byte that makes the descriptor worth carrying: a value of a
/// type describing none of these renders exactly as it always has.
fn describes_something(byte: u8) -> bool {
    matches!(
        byte,
        uint_desc::UINT
            | uint_desc::SET
            | uint_desc::VEC
            | uint_desc::F32
            | uint_desc::FROZEN
            | uint_desc::METHOD
    )
}

/// What a descriptor walk is for.
#[derive(Clone, Copy)]
enum Walk<'a> {
    /// A value a format site renders through its synthesized `to_string`.
    Render,
    /// A value a format site renders where a type inside it renders itself.
    Methods(MethodOf<'a>),
    /// A value the REPL or an encoder renders from the value alone.
    Repl,
    /// A value an ordering compares.
    Ordering,
    /// A map or set walked in the order of its keys.
    Keyed,
}

impl Walk<'_> {
    /// Describes every struct's fields, for a value rendered from the value
    /// alone rather than through its synthesized `to_string`.
    fn adts(self) -> bool {
        !matches!(self, Self::Render | Self::Methods(_))
    }

    /// Marks `f32` leaves, which only rendering distinguishes: an ordering
    /// compares an `f32` as the float its slot holds.
    fn f32s(self) -> bool {
        matches!(self, Self::Render | Self::Repl | Self::Methods(_))
    }

    /// Marks a `Vec` apart from a fixed array, which only rendering spells
    /// differently: an ordering compares both as the sequence they hold.
    fn vecs(self) -> bool {
        matches!(self, Self::Render | Self::Repl | Self::Methods(_))
    }

    /// Describes a map's values. A walk over a map orders by its keys alone,
    /// so its values stay as they are.
    fn map_values(self) -> bool {
        !matches!(self, Self::Keyed)
    }
}

/// Writes one descriptor.
struct Builder<'a, 'w> {
    tcx: &'a gossamer_types::TyCtxt,
    out: &'a mut Vec<u8>,
    walk: Walk<'w>,
    /// Whether the position is a map's key or a set's element. The container
    /// orders by it, so every field inside is described whatever the walk.
    keyed: bool,
    /// Where each user type described so far starts, and whether it was
    /// `keyed`. A type met again names that position instead of being
    /// described twice, which is what ends the descriptor of a recursive type.
    seen: Vec<(gossamer_types::Ty, bool, usize)>,
}

impl<'a, 'w> Builder<'a, 'w> {
    fn new(tcx: &'a gossamer_types::TyCtxt, out: &'a mut Vec<u8>, walk: Walk<'w>) -> Self {
        Self {
            tcx,
            out,
            walk,
            keyed: false,
            seen: Vec::new(),
        }
    }

    /// Whether every field of a user type is described here.
    fn describes_fields(&self) -> bool {
        self.keyed || self.walk.adts()
    }

    /// [`Self::push`] of `ty`, or the descriptor of nothing when there is none.
    fn push_or_none(
        &mut self,
        ty: Option<gossamer_types::Ty>,
        depth: u8,
        params: &[gossamer_types::Ty],
    ) {
        match ty {
            Some(ty) => self.push(ty, depth, params),
            None => self.out.push(uint_desc::NONE),
        }
    }

    /// [`Self::push`] of a map's key or a set's element.
    fn push_key(
        &mut self,
        ty: Option<gossamer_types::Ty>,
        depth: u8,
        params: &[gossamer_types::Ty],
    ) {
        let outer = std::mem::replace(&mut self.keyed, true);
        self.push_or_none(ty, depth, params);
        self.keyed = outer;
    }

    /// Names the position `ty` was described at, when it was.
    fn push_seen(&mut self, ty: gossamer_types::Ty) -> bool {
        let found = self
            .seen
            .iter()
            .find(|(seen, keyed, _)| *seen == ty && *keyed == self.keyed);
        let Some((_, _, at)) = found else {
            return false;
        };
        let distance = self.out.len() - at;
        self.out.push(uint_desc::BACK);
        self.out.extend(distance.to_string().bytes());
        self.out.push(uint_desc::METHOD_END);
        true
    }

    /// The tag of a number that needs its type to render or order.
    fn word_tag(&self, ty: gossamer_types::Ty) -> Option<u8> {
        use gossamer_types::{FloatTy, TyKind};
        if is_unsigned64(self.tcx, ty) {
            return Some(uint_desc::UINT);
        }
        let single = matches!(self.tcx.kind(ty), Some(TyKind::Float(FloatTy::F32)));
        (single && self.walk.f32s()).then_some(uint_desc::F32)
    }

    fn push(&mut self, ty: gossamer_types::Ty, depth: u8, params: &[gossamer_types::Ty]) {
        use gossamer_types::TyKind;
        // `depth` counts the user types expanded on the way here, which is the
        // only step a type without a position could repeat forever:
        // sequences, tuples, maps, and carriers nest only as far as the type
        // is written.
        if depth > 8 {
            self.out.push(uint_desc::NONE);
            return;
        }
        let tcx = self.tcx;
        let peeled = peel_refs(tcx, ty);
        if let Some(tag) = self.word_tag(peeled) {
            self.out.push(tag);
            return;
        }
        let is_user_type = matches!(
            tcx.kind(peeled),
            Some(TyKind::Adt { def, .. }) if def.local < u32::MAX - 64
        );
        let fixed = is_user_type && !tcx.ty_contains_param(peeled);
        if fixed && self.push_seen(peeled) {
            return;
        }
        let start = self.out.len();
        if let Walk::Methods(method_of) = self.walk
            && let Some(method) = method_of(peeled)
        {
            self.out.push(uint_desc::METHOD);
            self.out.extend(method.as_bytes());
            self.out.push(uint_desc::METHOD_END);
        }
        match tcx.kind(peeled) {
            Some(TyKind::Param { idx, .. }) => {
                self.push_or_none(params.get(idx.0 as usize).copied(), depth, &[]);
            }
            // A `Vec` renders in its spelling; a fixed array and a slice
            // are written in bare brackets and render that way.
            Some(TyKind::Vec(elem)) if self.walk.vecs() => {
                self.out.push(uint_desc::VEC);
                self.push(*elem, depth, params);
            }
            Some(TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. }) => {
                self.out.push(uint_desc::SEQ);
                self.push(*elem, depth, params);
            }
            Some(TyKind::Tuple(elems)) => {
                let Some(arity) = desc_count(elems.len()) else {
                    self.out.push(uint_desc::NONE);
                    return;
                };
                self.out.push(uint_desc::TUPLE);
                self.out.push(arity);
                for elem in elems {
                    self.push(*elem, depth, params);
                }
            }
            Some(TyKind::HashMap { key, value, .. }) => {
                self.out.push(uint_desc::MAP);
                self.push_key(Some(*key), depth, params);
                if self.walk.map_values() {
                    self.push(*value, depth, params);
                } else {
                    self.out.push(uint_desc::NONE);
                }
            }
            // `Option` and `Result` are the sentinel Adts `u32::MAX - 1` and
            // `u32::MAX`; a `Set` / `BTreeSet` is `u32::MAX - 7` / `- 18`.
            Some(TyKind::Adt { def, substs }) if def.local == u32::MAX - 1 => {
                self.out.push(uint_desc::OPTION);
                self.push_or_none(substs.types().first().copied(), depth, params);
            }
            Some(TyKind::Adt { def, substs }) if def.local == u32::MAX => {
                let tys = substs.types();
                self.out.push(uint_desc::RESULT);
                self.push_or_none(tys.first().copied(), depth, params);
                self.push_or_none(tys.get(1).copied(), depth, params);
            }
            // `Deque` (-19), `MaxHeap` (-28), `MinHeap` (-30), `Queue` (-31),
            // and `Stack` (-32) keep their elements in a runtime registry, so
            // the descriptor travels on the handle.
            Some(TyKind::Adt { def, substs })
                if matches!(u32::MAX - def.local, 19 | 28 | 30 | 31 | 32) =>
            {
                let elem = substs.types().first().copied();
                self.out.push(uint_desc::CONTAINER);
                self.push_carried(elem, false, depth, params);
            }
            Some(TyKind::Adt { def, substs })
                if def.local == u32::MAX - 7 || def.local == u32::MAX - 18 =>
            {
                self.push_set(substs.types().first().copied(), depth, params);
            }
            Some(TyKind::Adt { .. }) if tcx.frozen_payload(peeled).is_some() => {
                self.out.push(uint_desc::FROZEN);
                if let Some(payload) = tcx.frozen_payload(peeled) {
                    self.push(payload, depth, params);
                }
            }
            // A program renders a struct through the `to_string` synthesized
            // for its type, which describes each field at the format site
            // inside it. A field declared with a type parameter is the
            // exception: that site sees only the parameter, so the
            // instantiated type is described here, where the concrete type is
            // known. The REPL describes every field, since it renders from the
            // value alone, and an ordering describes the enums it compares.
            Some(TyKind::Adt { def, substs }) if def.local < u32::MAX - 16 => {
                let (def, substs) = (*def, substs.clone());
                if fixed {
                    self.seen.push((peeled, self.keyed, start));
                }
                if tcx.enum_variant_tys(def).is_some() {
                    self.push_enum(def, &substs, depth, params);
                } else {
                    self.push_struct(def, &substs, depth, params);
                }
            }
            _ => self.out.push(uint_desc::NONE),
        }
    }

    /// The descriptor of an element whose container takes it away on its own
    /// handle, so nothing in it may name a position outside it.
    fn push_carried(
        &mut self,
        elem: Option<gossamer_types::Ty>,
        keyed: bool,
        depth: u8,
        params: &[gossamer_types::Ty],
    ) {
        let outer = std::mem::take(&mut self.seen);
        if keyed {
            self.push_key(elem, depth, params);
        } else {
            self.push_or_none(elem, depth, params);
        }
        self.seen = outer;
    }

    /// The descriptor of a `Set` / `BTreeSet` whose element is `elem`: the set
    /// tag and the element's descriptor when that element describes
    /// anything, and nothing otherwise.
    fn push_set(
        &mut self,
        elem: Option<gossamer_types::Ty>,
        depth: u8,
        params: &[gossamer_types::Ty],
    ) {
        let start = self.out.len();
        self.out.push(uint_desc::SET);
        self.push_carried(elem, true, depth, params);
        if self.out[start + 1..].iter().all(|b| *b == uint_desc::NONE) {
            self.out.truncate(start);
            self.out.push(uint_desc::NONE);
        }
    }

    /// `substs` with each parameter of the enclosing type resolved: a field's
    /// declared type names its type's parameters, so it reads them from
    /// this instantiation's arguments.
    fn resolved_args(
        &self,
        substs: &gossamer_types::Substs,
        params: &[gossamer_types::Ty],
    ) -> Vec<gossamer_types::Ty> {
        substs
            .types()
            .iter()
            .map(|arg| match self.tcx.kind(*arg) {
                Some(gossamer_types::TyKind::Param { idx, .. }) => {
                    params.get(idx.0 as usize).copied().unwrap_or(*arg)
                }
                _ => *arg,
            })
            .collect()
    }

    /// The descriptor of the user struct `def` instantiated with `substs`:
    /// every field where the value alone is read, and otherwise only the
    /// fields declared with a type parameter.
    fn push_struct(
        &mut self,
        def: gossamer_resolve::DefId,
        substs: &gossamer_types::Substs,
        depth: u8,
        params: &[gossamer_types::Ty],
    ) {
        let tcx = self.tcx;
        let args = self.resolved_args(substs, params);
        let declared = tcx.struct_field_tys(def);
        let every_field = self.describes_fields();
        let counted = tcx
            .adt_field_tys(def, substs)
            .filter(|_| every_field || !substs.is_empty())
            .and_then(|fields| Some((fields, desc_count(fields.len())?)));
        let Some((fields, count)) = counted else {
            self.out.push(uint_desc::NONE);
            return;
        };
        self.out.push(uint_desc::ADT);
        self.out.push(count);
        for (index, field) in fields.iter().enumerate() {
            let generic = declared
                .and_then(|declared| declared.get(index))
                .is_some_and(|declared| crate::compile::mentions_param(tcx, *declared));
            if every_field || generic {
                self.push(*field, depth + 1, &args);
            } else {
                self.out.push(uint_desc::NONE);
            }
        }
    }

    /// The descriptor of the user enum `def` instantiated with `substs`: its
    /// variant count, then each variant's field count and fields.
    fn push_enum(
        &mut self,
        def: gossamer_resolve::DefId,
        substs: &gossamer_types::Substs,
        depth: u8,
        params: &[gossamer_types::Ty],
    ) {
        let tcx = self.tcx;
        let args = self.resolved_args(substs, params);
        let counted = tcx
            .enum_variant_tys_of(def, substs)
            .filter(|variants| {
                self.describes_fields() && variants.iter().any(|fields| !fields.is_empty())
            })
            .filter(|variants| variants.iter().all(|f| desc_count(f.len()).is_some()))
            .and_then(|variants| Some((variants, desc_count(variants.len())?)));
        let Some((variants, count)) = counted else {
            self.out.push(uint_desc::NONE);
            return;
        };
        self.out.push(uint_desc::ENUM);
        self.out.push(count);
        for fields in variants {
            self.out.extend(desc_count(fields.len()));
            for field in fields {
                self.push(*field, depth + 1, &args);
            }
        }
    }
}
