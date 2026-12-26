/// The classified body of one struct the synthesizer may emit for.
enum SerdeShape {
    Named(Vec<(String, FieldKind)>, HashMap<String, SerdeField>),
    Tuple(Vec<FieldKind>),
    Enum(Vec<(String, VariantPayload)>),
}

/// How one variant of an enum carries its payload.
enum VariantPayload {
    Unit,
    Tuple(Vec<FieldKind>),
    Named(Vec<(String, FieldKind)>),
}

/// Whether a missing or skipped field with these options reads as its type's
/// zero value, which for a user type calls its `default()`.
fn reads_zero_default(options: &SerdeField) -> bool {
    match &options.default {
        Some(FieldDefault::Zero) => true,
        Some(FieldDefault::Value(_) | FieldDefault::Declared(_)) => false,
        None => options.skip,
    }
}

impl SerdeShape {
    fn kinds(&self) -> Box<dyn Iterator<Item = &FieldKind> + '_> {
        match self {
            Self::Named(fields, _) => Box::new(fields.iter().map(|(_, kind)| kind)),
            Self::Tuple(fields) => Box::new(fields.iter()),
            Self::Enum(variants) => Box::new(variants.iter().flat_map(|(_, payload)| {
                let kinds: Box<dyn Iterator<Item = &FieldKind> + '_> = match payload {
                    VariantPayload::Unit => Box::new(std::iter::empty()),
                    VariantPayload::Tuple(fields) => Box::new(fields.iter()),
                    VariantPayload::Named(fields) => Box::new(fields.iter().map(|(_, k)| k)),
                };
                kinds
            })),
        }
    }
}

/// True when every user type this field kind reaches has a synthesized
/// serializer of its own, so the emitted body can call it.
fn kind_is_emittable(kind: &FieldKind, emittable: &HashSet<String>) -> bool {
    match kind {
        FieldKind::Struct(ty) | FieldKind::Enum(ty) => emittable.contains(&ty.symbol),
        FieldKind::Vec(inner)
        | FieldKind::Option(inner)
        | FieldKind::Map(inner)
        | FieldKind::Array(inner, _) => {
            kind_is_emittable(inner, emittable)
        }
        FieldKind::Tuple(elems) => elems.iter().all(|e| kind_is_emittable(e, emittable)),
        FieldKind::Int(_)
        | FieldKind::U64(_)
        | FieldKind::I64
        | FieldKind::Float(_)
        | FieldKind::Bool
        | FieldKind::Char
        | FieldKind::String
        | FieldKind::Json => true,
    }
}

/// Declares the serde stubs a program's calls need: for every type a serde
/// turbofish names whose fields all classify, `__gos_serde_<op>_<T>` for
/// each operation, with no body. The calls are checked against them like
/// any other, and the HIR serde pass writes their bodies from the checked
/// types. Returns the generated source, empty when no call names a type.
#[must_use]
pub fn synthesize_serde_impls(parsed: &SourceFile) -> String {
    serde_impls(parsed, |_| true)
}

/// [`synthesize_serde_impls`] for a program tree that also carries the
/// injected stdlib structs, so a program field of one classifies: stubs are
/// declared for the program's own types only, since the injected source
/// declares its structs' codecs itself.
#[must_use]
pub fn synthesize_program_serde_impls(parsed: &SourceFile) -> String {
    serde_impls(parsed, |symbol| !symbol.starts_with("__gos_"))
}

fn serde_impls(parsed: &SourceFile, declares: impl Fn(&str) -> bool) -> String {
    let named = named_serde_symbols(parsed);
    if named.is_empty() {
        return String::new();
    }
    let struct_names = struct_identities(parsed);
    let aliases = alias_targets(&parsed.items);
    let mut classified = classify_structs(parsed, &struct_names, &aliases);
    classified.extend(classify_enums(parsed, &struct_names, &aliases));
    let emittable = settle_emittable(&classified);
    let mut out = String::new();
    for (ty, _) in &classified {
        if emittable.contains(&ty.symbol) && named.contains(&ty.symbol) && declares(&ty.symbol) {
            emit_stubs(&mut out, ty);
        }
    }
    emit_default_checks(&mut out, &classified, &emittable, &named);
    out
}

/// The symbols of the types the program's serde turbofish calls name,
/// through the same index the call rewrite resolves them with.
fn named_serde_symbols(parsed: &SourceFile) -> HashSet<String> {
    // Inference writes the turbofish a bare `from_json(..)` call lacks, so
    // it runs on a copy, and only when the tree has such a call.
    let inferred;
    let tree = if calls_bare_from_json(parsed) {
        let mut copy = parsed.clone();
        infer_serde_turbofish(&mut copy);
        inferred = copy;
        &inferred
    } else {
        parsed
    };
    let mut calls = collect_serde_turbofish_calls(tree);
    if calls.is_empty() {
        return HashSet::new();
    }
    // A generic helper codes its type parameter in the copies its call sites
    // specialize, each naming a concrete type that needs its codec.
    let specialized;
    let tree = if calls
        .iter()
        .any(|(_, target, ..)| matches!(target, SerdeCallTarget::TypeParameter(_)))
    {
        let mut copy = tree.clone();
        specialize_inline_for_generics(&mut copy);
        calls = collect_serde_turbofish_calls(&copy);
        specialized = copy;
        &specialized
    } else {
        tree
    };
    let symbols = serde_symbol_index(tree);
    calls
        .into_iter()
        .filter_map(|(_, target, _, module)| match target {
            SerdeCallTarget::Named(written) | SerdeCallTarget::Inner(written) => {
                Some(serde_symbol_for(&symbols, &module, &written))
            }
            SerdeCallTarget::TypeParameter(_) => None,
        })
        .collect()
}

/// Whether `parsed` calls `from_json` or `json::from_value` without a
/// turbofish, the call shapes [`infer_serde_turbofish`] completes.
fn calls_bare_from_json(parsed: &SourceFile) -> bool {
    struct Finder(bool);
    impl gossamer_ast::Visitor for Finder {
        fn visit_expr(&mut self, expr: &gossamer_ast::expr::Expr) {
            if self.0 {
                return;
            }
            if let gossamer_ast::expr::ExprKind::Path(path) = &expr.kind
                && let Some(segment) = path.segments.last()
                && matches!(
                    (path.segments.len(), segment.name.name.as_str()),
                    (1, "from_json") | (_, "from_value") | (2.., "decode" | "from_yaml" | "from_toml")
                )
                && segment.generics.is_empty()
            {
                self.0 = true;
                return;
            }
            gossamer_ast::visitor::walk_expr(self, expr);
        }
    }
    let mut finder = Finder(false);
    gossamer_ast::Visitor::visit_source_file(&mut finder, parsed);
    finder.0
}

/// The six operations' stubs for `ty`. A body is never run: the HIR serde
/// pass replaces it.
fn emit_stubs(out: &mut String, ty: &TyId) {
    let name = ty.path.as_str();
    for op in ["to_json", "to_toml", "to_yaml"] {
        out.push_str(&format!(
            "pub fn {}(value: {name}, sort: bool = false) -> Result<String, errors::Error> {{\n    panic(\"{op} is generated after checking\")\n}}\n\n",
            serde_fn(op, &ty.symbol)
        ));
    }
    for op in ["from_json", "from_toml", "from_yaml"] {
        // `duplicate_keys`: the `json::DuplicateKeys` index a call's argument
        // of that name became; TOML refuses a repeated key in its grammar.
        let duplicates = if op == "from_toml" { "" } else { ", duplicate_keys: i64 = 0" };
        out.push_str(&format!(
            "pub fn {}(text: &String{duplicates}) -> Result<{name}, errors::Error> {{\n    panic(\"{op} is generated after checking\")\n}}\n\n",
            serde_fn(op, &ty.symbol)
        ));
    }
}

/// A `#[default]` or `#[skip]` field of a user type is filled with that
/// type's `default()`. For each such field a type the stubs reach declares,
/// a function the checker sees names that call, so a type without one is
/// reported as it would be anywhere else.
fn emit_default_checks(
    out: &mut String,
    classified: &[(TyId, SerdeShape)],
    emittable: &HashSet<String>,
    named: &HashSet<String>,
) {
    let shapes: HashMap<&str, &SerdeShape> =
        classified.iter().map(|(ty, shape)| (ty.symbol.as_str(), shape)).collect();
    let mut reached: Vec<&str> = named
        .iter()
        .map(String::as_str)
        .filter(|s| emittable.contains(*s))
        .collect();
    let mut seen: HashSet<&str> = reached.iter().copied().collect();
    while let Some(symbol) = reached.pop() {
        let Some(shape) = shapes.get(symbol) else {
            continue;
        };
        for kind in shape.kinds() {
            for user in kind.user_types() {
                if seen.insert(user.symbol.as_str()) {
                    reached.push(user.symbol.as_str());
                }
            }
        }
    }
    for (ty, shape) in classified {
        if !seen.contains(ty.symbol.as_str()) {
            continue;
        }
        let SerdeShape::Named(fields, options) = shape else {
            continue;
        };
        let defaults: Vec<String> = fields
            .iter()
            .filter(|(field, kind)| {
                options.get(field).is_some_and(reads_zero_default) && kind.reaches_user_type()
            })
            .map(|(_, kind)| kind.default_literal())
            .collect();
        if defaults.is_empty() {
            continue;
        }
        out.push_str(&format!("fn __gos_serde_defaults_{}() {{\n", ty.symbol));
        for value in defaults {
            out.push_str(&format!("    let _ = {value}\n"));
        }
        out.push_str("}\n\n");
    }
}

/// The serde shape of every non-generic struct whose fields all classify.
fn classify_structs(
    parsed: &SourceFile,
    struct_names: &StructIdentities,
    aliases: &HashMap<String, gossamer_ast::Type>,
) -> Vec<(TyId, SerdeShape)> {
    let mut classified = Vec::new();
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        let ItemKind::Struct(decl) = &item.kind else {
            continue;
        };
        if !decl.generics.params.is_empty() {
            continue;
        }
        let ty = TyId::new(&module, &decl.name.name);
        match &decl.body {
            StructBody::Named(fields) => {
                let typed: Option<Vec<(String, FieldKind)>> = fields
                    .iter()
                    .map(|f| {
                        FieldKind::from_type(&f.ty, &module, struct_names, aliases)
                            .map(|k| (f.name.name.clone(), k))
                    })
                    .collect();
                let options: HashMap<String, SerdeField> = fields
                    .iter()
                    .map(|f| (f.name.name.clone(), SerdeField::of(&f.attrs)))
                    .collect();
                if let Some(typed) = typed {
                    classified.push((ty, SerdeShape::Named(typed, options)));
                }
            }
            StructBody::Tuple(fields) => {
                let typed: Option<Vec<FieldKind>> = fields
                    .iter()
                    .map(|f| FieldKind::from_type(&f.ty, &module, struct_names, aliases))
                    .collect();
                if let Some(typed) = typed {
                    classified.push((ty, SerdeShape::Tuple(typed)));
                }
            }
            // A unit struct is the zero-field named shape, so it encodes as
            // the empty object `Unit {}` encodes as.
            StructBody::Unit => {
                classified.push((ty, SerdeShape::Named(Vec::new(), HashMap::new())));
            }
        }
    }
    classified
}

/// The serde shape of every non-generic enum whose payloads all classify.
fn classify_enums(
    parsed: &SourceFile,
    struct_names: &StructIdentities,
    aliases: &HashMap<String, gossamer_ast::Type>,
) -> Vec<(TyId, SerdeShape)> {
    let mut classified = Vec::new();
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        let ItemKind::Enum(decl) = &item.kind else {
            continue;
        };
        if !decl.generics.params.is_empty() {
            continue;
        }
        let classify =
            |ty: &gossamer_ast::Type| FieldKind::from_type(ty, &module, struct_names, aliases);
        let variants: Option<Vec<(String, VariantPayload)>> = decl
            .variants
            .iter()
            .map(|variant| {
                let payload = match &variant.body {
                    StructBody::Unit => VariantPayload::Unit,
                    StructBody::Tuple(fields) => VariantPayload::Tuple(
                        fields.iter().map(|f| classify(&f.ty)).collect::<Option<_>>()?,
                    ),
                    StructBody::Named(fields) => VariantPayload::Named(
                        fields
                            .iter()
                            .map(|f| classify(&f.ty).map(|k| (f.name.name.clone(), k)))
                            .collect::<Option<_>>()?,
                    ),
                };
                Some((variant.name.name.clone(), payload))
            })
            .collect();
        if let Some(variants) = variants {
            classified.push((TyId::new(&module, &decl.name.name), SerdeShape::Enum(variants)));
        }
    }
    classified
}

/// The types whose serializers are emitted. A field naming a user struct is
/// emittable only when that struct's own serializer is emitted, and
/// classification answers per type, so the set has to settle: dropping one
/// type can drop the types that reach it, however deep the nesting runs.
fn settle_emittable(classified: &[(TyId, SerdeShape)]) -> HashSet<String> {
    let mut emittable: HashSet<String> =
        classified.iter().map(|(ty, _)| ty.symbol.clone()).collect();
    loop {
        let mut dropped = false;
        for (ty, shape) in classified {
            if !emittable.contains(&ty.symbol) {
                continue;
            }
            if !shape.kinds().all(|kind| kind_is_emittable(kind, &emittable)) {
                emittable.remove(&ty.symbol);
                dropped = true;
            }
        }
        if !dropped {
            return emittable;
        }
    }
}

fn named_struct_literal(name: &str, fields: &[(&str, &str)]) -> String {
    let parts = fields
        .iter()
        .map(|(field, value)| format!("{field}: {value}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{name} {{ {parts} }}")
}

/// Extracts the trait names listed in an item's `#[derive(...)]`
/// attributes (e.g. `["Clone", "PartialEq"]`). Multiple `#[derive(...)]`
/// attributes accumulate.
fn derive_list(attrs: &gossamer_ast::Attrs) -> Vec<String> {
    let mut out = Vec::new();
    for attr in &attrs.outer {
        let is_derive =
            attr.path.segments.len() == 1 && attr.path.segments[0].name.name == "derive";
        if !is_derive {
            continue;
        }
        if let Some(tokens) = &attr.tokens {
            for tok in tokens.split(',') {
                let name = tok.trim();
                if !name.is_empty() {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
}

/// Head name of a `Type` that is a single-segment path (`Point` ->
/// `"Point"`), used to attach an `impl` block to its target type.
fn type_head_name(ty: &gossamer_ast::Type) -> Option<&str> {
    match &ty.kind {
        TypeKind::Path(path) if path.segments.len() == 1 => {
            Some(path.segments[0].name.name.as_str())
        }
        _ => None,
    }
}

/// The `cmp` lines that order one field of a derived comparison.
///
/// `<` on a field recurses into that type's own `cmp`, which every shape has
/// except `Option`: nothing declares `Option::cmp`, so a type carrying one
/// derived a body naming a function that does not exist. The arms are spelled
/// out here instead, following the language's own rule for an enum - by
/// variant rank, then payload. `Some` is declared first, so it orders before
/// `None`, which is the order a sort of bare `Option`s already gives.
fn derived_cmp_field(ty: &gossamer_ast::Type, mine: &str, theirs: &str) -> String {
    if type_head_name(ty) != Some("Option") {
        return scalar_cmp_lines(is_float_type(ty), mine, theirs);
    }
    let inner_float = option_payload(ty).is_some_and(is_float_type);
    format!(
        "        if {mine}.is_some() && {theirs}.is_none() {{ return -1 }}\n\
         \x20       if {mine}.is_none() && {theirs}.is_some() {{ return 1 }}\n\
         \x20       if {mine}.is_some() && {theirs}.is_some() {{\n\
         {}\
         \x20       }}\n",
        scalar_cmp_lines(
            inner_float,
            &format!("{mine}.unwrap()"),
            &format!("{theirs}.unwrap()")
        )
    )
}

/// The `cmp` lines ordering two values of one type. A float follows the
/// language's float order, which `<` alone cannot give: every NaN is one
/// value above every number, and `-0.0` sits just below `0.0` (their
/// reciprocals are the two infinities).
fn scalar_cmp_lines(float: bool, mine: &str, theirs: &str) -> String {
    if !float {
        return format!(
            "        if {mine} < {theirs} {{ return -1 }}\n        if {theirs} < {mine} {{ return 1 }}\n"
        );
    }
    format!(
        "        if {mine}.is_nan() || {theirs}.is_nan() {{\n\
         \x20           if !{theirs}.is_nan() {{ return 1 }}\n\
         \x20           if !{mine}.is_nan() {{ return -1 }}\n\
         \x20       }} else {{\n\
         \x20           if {mine} < {theirs} {{ return -1 }}\n\
         \x20           if {theirs} < {mine} {{ return 1 }}\n\
         \x20           if 1.0 / {mine} < 1.0 / {theirs} {{ return -1 }}\n\
         \x20           if 1.0 / {theirs} < 1.0 / {mine} {{ return 1 }}\n\
         \x20       }}\n"
    )
}

fn is_float_type(ty: &gossamer_ast::Type) -> bool {
    matches!(type_head_name(ty), Some("f64" | "f32"))
}

/// The `T` of an `Option<T>` field type.
fn option_payload(ty: &gossamer_ast::Type) -> Option<&gossamer_ast::Type> {
    let TypeKind::Path(path) = &ty.kind else {
        return None;
    };
    match path.segments.last()?.generics.first()? {
        gossamer_ast::GenericArg::Type(inner) => Some(inner),
        gossamer_ast::GenericArg::Const(_) => None,
    }
}

/// Scalar field types a synthesized `fmt` can render directly via
/// `format!("{}", field)` on every tier.
fn is_scalar_fmt_name(name: &str) -> bool {
    matches!(
        name,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
            | "bool"
            | "char"
            | "String"
    )
}

/// Whether a field type renders inside a synthesized `fmt` on the compiled
/// tiers: a scalar, a struct / enum that itself ends up with a `fmt` (tracked
/// in `formattable`), or a sequence, `Option`, or tuple over those - each
/// renders through the element's own descriptor. A `Map`, a `Set`, a channel,
/// and a function type are excluded, so a type carrying one keeps the
/// runtime's default render and gets no implicit `fmt`.
/// Type-parameter names a declaration introduces.
fn param_name_set(generics: &gossamer_ast::Generics) -> HashSet<String> {
    generics
        .params
        .iter()
        .filter_map(|p| match p {
            gossamer_ast::GenericParam::Type { name, .. } => Some(name.name.clone()),
            _ => None,
        })
        .collect()
}

fn ty_is_renderable(
    ty: &gossamer_ast::Type,
    formattable: &HashSet<String>,
    params: &HashSet<String>,
    aliases: &HashMap<String, gossamer_ast::Type>,
) -> bool {
    ty_is_renderable_within(ty, formattable, params, aliases, 0)
}

/// [`ty_is_renderable`] with `depth` bounding alias expansion, per
/// [`MAX_ALIAS_DEPTH`].
fn ty_is_renderable_within(
    ty: &gossamer_ast::Type,
    formattable: &HashSet<String>,
    params: &HashSet<String>,
    aliases: &HashMap<String, gossamer_ast::Type>,
    depth: u32,
) -> bool {
    match &ty.kind {
        // A foreign pointer renders as its address, `Ptr(0x..)`, whatever it
        // points at.
        TypeKind::Path(path) if is_foreign_pointer_path(path) => true,
        // A JSON value renders as the document it holds on every tier.
        TypeKind::Path(path) if is_json_value_path(path) => true,
        TypeKind::Path(path) if path.segments.len() > 1 => {
            path.segments.iter().all(|segment| segment.generics.is_empty())
                && formattable.contains(&type_path_spelling(path))
        }
        TypeKind::Path(path) if path.segments.len() == 1 => {
            let seg = &path.segments[0];
            let name = seg.name.name.as_str();
            // Whether a field typed by one of the declaration's own
            // parameters renders depends on the argument each instantiation
            // supplies, which is not known here. A generic type asks for its
            // `fmt` with `#[derive(Debug)]`, where the author has the
            // instantiations in view.
            if params.contains(name) {
                return false;
            }
            // `Box` / `Arc` / `Rc` are transparent, so a value inside one
            // renders exactly as the value does. This is what lets a
            // recursive type reach its own `fmt`.
            if matches!(name, "Box" | "Arc" | "Rc") {
                return match seg.generics.as_slice() {
                    [gossamer_ast::GenericArg::Type(inner)] => {
                        ty_is_renderable_within(inner, formattable, params, aliases, depth)
                    }
                    _ => false,
                };
            }
            // A sequence or an `Option` renders element by element, and a
            // `Frozen` as the value it shares, so each renders exactly when
            // its argument does.
            if matches!(name, "Vec" | "Option" | "Frozen") {
                return match seg.generics.as_slice() {
                    [gossamer_ast::GenericArg::Type(inner)] => {
                        ty_is_renderable_within(inner, formattable, params, aliases, depth)
                    }
                    _ => false,
                };
            }
            // A `Result` renders through whichever arm it holds, so it
            // renders when both of them do.
            if name == "Result" {
                return seg.generics.len() == 2
                    && seg.generics.iter().all(|arg| match arg {
                        gossamer_ast::GenericArg::Type(inner) => {
                            ty_is_renderable_within(inner, formattable, params, aliases, depth)
                        }
                        gossamer_ast::GenericArg::Const(_) => false,
                    });
            }
            // A keyed, ordered, or slot-backed container renders through
            // the runtime, element by element, so it renders exactly when
            // every type it holds does.
            if matches!(
                name,
                "Map"
                    | "BTreeMap"
                    | "Set"
                    | "BTreeSet"
                    | "Deque"
                    | "Queue"
                    | "Stack"
                    | "MaxHeap"
                    | "MinHeap"
            ) {
                return !seg.generics.is_empty()
                    && seg.generics.iter().all(|arg| match arg {
                        gossamer_ast::GenericArg::Type(inner) => {
                            ty_is_renderable_within(inner, formattable, params, aliases, depth)
                        }
                        gossamer_ast::GenericArg::Const(_) => false,
                    });
            }
            if !seg.generics.is_empty() {
                return false;
            }
            if is_scalar_fmt_name(name) || formattable.contains(name) {
                return true;
            }
            // A transparent alias stands for its target, so a field typed by
            // one renders exactly as a field of the target does.
            match aliases.get(name) {
                Some(target) if depth < MAX_ALIAS_DEPTH => {
                    ty_is_renderable_within(target, formattable, params, aliases, depth + 1)
                }
                _ => false,
            }
        }
        TypeKind::Ref { inner, .. } => {
            ty_is_renderable_within(inner, formattable, params, aliases, depth)
        }
        // A slice and a fixed array render like the sequence they are; a
        // tuple renders field by field.
        TypeKind::Slice(inner) | TypeKind::Array { elem: inner, .. } => {
            ty_is_renderable_within(inner, formattable, params, aliases, depth)
        }
        TypeKind::Tuple(elems) => elems
            .iter()
            .all(|e| ty_is_renderable_within(e, formattable, params, aliases, depth)),
        _ => false,
    }
}

/// Type heads whose values carry no meaningful equality / ordering, so a
/// synthesized `self.f == other.f` over a field of one would not typecheck.
/// A struct carrying one of these gets no automatic comparison (comparing it
/// is then a clean check error, never a miscompile).
fn is_noncomparable_head(name: &str) -> bool {
    matches!(
        name,
        "Sender"
            | "Receiver"
            | "Mutex"
            | "RwLock"
            | "JoinHandle"
            | "WaitGroup"
            | "Once"
            | "Context"
            | "AtomicBool"
            | "AtomicI8"
            | "AtomicI16"
            | "AtomicI32"
            | "AtomicI64"
            | "AtomicU8"
            | "AtomicU16"
            | "AtomicU32"
            | "AtomicU64"
            | "AtomicUsize"
            | "AtomicIsize"
    )
}

/// Every non-generic alias and newtype declared under each name, from every
/// module. Names collide across modules (`pub type Id = inner::Id` re-exports
/// the `newtype Id` it names), so each name keeps all its targets.
fn alias_candidates(items: &[Item]) -> HashMap<String, Vec<gossamer_ast::Type>> {
    let mut out: HashMap<String, Vec<gossamer_ast::Type>> = HashMap::new();
    for (_, item) in flatten_active_items_with_modules(items) {
        if let ItemKind::TypeAlias(decl) = &item.kind
            && decl.generics.params.is_empty()
        {
            out.entry(decl.name.name.clone()).or_default().push(decl.ty.clone());
        }
    }
    out
}

/// Whether every type declared under the alias `name` satisfies `admits`.
/// A target that names `name` again re-exports a declaration that is itself
/// in the list, so it is skipped; at least one other target must remain.
fn alias_targets_all(
    name: &str,
    aliases: &HashMap<String, Vec<gossamer_ast::Type>>,
    depth: u32,
    admits: impl Fn(&gossamer_ast::Type) -> bool,
) -> bool {
    if depth >= MAX_ALIAS_DEPTH {
        return false;
    }
    let Some(targets) = aliases.get(name) else {
        return false;
    };
    let mut real = targets
        .iter()
        .filter(|target| match &target.kind {
            TypeKind::Path(path) => path.segments.last().is_none_or(|seg| seg.name.name != name),
            _ => true,
        })
        .peekable();
    real.peek().is_some() && real.all(admits)
}

/// Container heads whose `==` compares their contents on every tier, given
/// element types that compare.
fn is_equatable_container_head(name: &str) -> bool {
    matches!(
        name,
        "Option" | "Result" | "Vec" | "Map" | "Set" | "BTreeMap" | "BTreeSet" | "Frozen"
    )
}

/// Container heads whose `<` orders their contents on every tier, given
/// element types that order.
fn is_orderable_container_head(name: &str) -> bool {
    matches!(name, "Option" | "Result" | "Vec" | "Frozen")
}

/// Whether every type argument of `seg` satisfies `admits`, the segment
/// having at least one.
fn generic_args_all(
    seg: &gossamer_ast::TypePathSegment,
    admits: impl Fn(&gossamer_ast::Type) -> bool,
) -> bool {
    !seg.generics.is_empty()
        && seg.generics.iter().all(|arg| match arg {
            gossamer_ast::GenericArg::Type(t) => admits(t),
            gossamer_ast::GenericArg::Const(_) => false,
        })
}

/// A field type over which a synthesized `eq` is correct and lowers
/// identically on every tier: a scalar / `String` leaf, a nested struct /
/// enum already proven comparable, an alias or newtype of one, or a tuple,
/// array, `Option`, `Result`, sequence, map, or set of those. Generic
/// parameters and channel / fn types are excluded; those need an explicit
/// `#[derive(PartialEq)]`. `depth` bounds alias expansion, per
/// [`MAX_ALIAS_DEPTH`].
fn ty_is_comparable(
    ty: &gossamer_ast::Type,
    comparable: &HashSet<String>,
    aliases: &HashMap<String, Vec<gossamer_ast::Type>>,
    depth: u32,
) -> bool {
    let inner = |t: &gossamer_ast::Type| ty_is_comparable(t, comparable, aliases, depth);
    match &ty.kind {
        TypeKind::Unit => true,
        TypeKind::Ref { inner: t, .. } => inner(t),
        TypeKind::Tuple(elems) => elems.iter().all(inner),
        TypeKind::Array { elem, .. } | TypeKind::Slice(elem) => inner(elem),
        TypeKind::Path(path) => {
            let Some(seg) = path.segments.last() else {
                return false;
            };
            if path.segments.len() > 1 && comparable.contains(&type_path_spelling(path)) {
                return true;
            }
            if is_json_value_path(path) {
                return true;
            }
            let name = seg.name.name.as_str();
            if !seg.generics.is_empty() {
                // A generic user type compares when it does for the arguments
                // it is given here: `more: Vec<Wrap<T>>` inside `Wrap<T>`.
                return (is_equatable_container_head(name) || comparable.contains(name))
                    && generic_args_all(seg, inner);
            }
            if is_noncomparable_head(name) {
                return false;
            }
            if is_scalar_fmt_name(name) || comparable.contains(name) {
                return true;
            }
            alias_targets_all(name, aliases, depth, |target| {
                ty_is_comparable(target, comparable, aliases, depth + 1)
            })
        }
        _ => false,
    }
}

/// Like [`ty_is_comparable`] but for ordering (`cmp`): maps and sets have no
/// order, so a type holding one gets `eq` but not `cmp`.
fn ty_is_orderable(
    ty: &gossamer_ast::Type,
    orderable: &HashSet<String>,
    aliases: &HashMap<String, Vec<gossamer_ast::Type>>,
    depth: u32,
) -> bool {
    let inner = |t: &gossamer_ast::Type| ty_is_orderable(t, orderable, aliases, depth);
    match &ty.kind {
        TypeKind::Unit => true,
        TypeKind::Ref { inner: t, .. } => inner(t),
        TypeKind::Tuple(elems) => elems.iter().all(inner),
        TypeKind::Array { elem, .. } | TypeKind::Slice(elem) => inner(elem),
        TypeKind::Path(path) => {
            let Some(seg) = path.segments.last() else {
                return false;
            };
            if path.segments.len() > 1 && orderable.contains(&type_path_spelling(path)) {
                return true;
            }
            let name = seg.name.name.as_str();
            if !seg.generics.is_empty() {
                return (is_orderable_container_head(name) || orderable.contains(name))
                    && generic_args_all(seg, inner);
            }
            if is_noncomparable_head(name) {
                return false;
            }
            if is_scalar_fmt_name(name) || orderable.contains(name) {
                return true;
            }
            alias_targets_all(name, aliases, depth, |target| {
                ty_is_orderable(target, orderable, aliases, depth + 1)
            })
        }
        _ => false,
    }
}

/// Whether `ty` spells `json::Value`.
fn is_json_value_ty(ty: &gossamer_ast::Type) -> bool {
    json_module_spelling(ty).is_some()
}

/// The module path a `json::Value` type is spelled through (`json`, or
/// `std::encoding::json`), which the declaring module has in scope.
fn json_module_spelling(ty: &gossamer_ast::Type) -> Option<String> {
    let TypeKind::Path(path) = &ty.kind else {
        return None;
    };
    if !is_json_value_path(path) {
        return None;
    }
    let names: Vec<&str> = path.segments.iter().map(|segment| segment.name.name.as_str()).collect();
    Some(names[..names.len() - 1].join("::"))
}

/// Whether `path` spells `ffi::Ptr<T>`: bare, through `ffi` or `std::ffi`, or
/// as the injected struct the stdlib surface rewrite gives those spellings.
fn is_foreign_pointer_path(path: &gossamer_ast::TypePath) -> bool {
    let Some((last, prefix)) = path.segments.split_last() else {
        return false;
    };
    last.generics.len() == 1
        && match last.name.name.as_str() {
            "Ptr" => prefix
                .iter()
                .all(|seg| matches!(seg.name.name.as_str(), "std" | "ffi")),
            "__gos_ffi_Ptr" => prefix.is_empty(),
            _ => false,
        }
}

/// Whether `path` spells `json::Value`, which compares by the document it
/// holds on every tier.
fn is_json_value_path(path: &gossamer_ast::TypePath) -> bool {
    let names: Vec<&str> = path
        .segments
        .iter()
        .map(|segment| crate::autoderive::std_module_head(&segment.name.name))
        .collect();
    names.ends_with(&["json", "Value"])
}

fn type_path_spelling(path: &gossamer_ast::TypePath) -> String {
    path.segments.iter().map(|segment| segment.name.name.as_str()).collect::<Vec<_>>().join("::")
}

/// The dependency package `module` sits in, `""` in the entry's own.
fn package_of<'m>(packages: &HashSet<String>, module: &'m str) -> &'m str {
    let first = module.split("::").next().unwrap_or_default();
    if packages.contains(first) { first } else { "" }
}

/// The identities a path written in `module` may name, in the order the
/// resolver tries them: `crate`, `self`, and `super` anchor it; otherwise it
/// reads from `module`, then its package root, then the bundle root.
fn anchored_candidates(module: &str, package: &str, mut names: Vec<&str>) -> Vec<String> {
    let mut scope = module.to_string();
    let mut anchored = true;
    match names.first().copied() {
        Some("crate") => {
            scope = package.to_string();
            names.remove(0);
        }
        Some("self") => {
            names.remove(0);
        }
        Some("super") => {}
        _ => anchored = false,
    }
    while names.first() == Some(&"super") {
        scope = owner_module(&scope).to_string();
        names.remove(0);
    }
    let relative = names.join("::");
    let join = |base: &str| if base.is_empty() { relative.clone() } else { format!("{base}::{relative}") };
    if anchored {
        return vec![join(&scope)];
    }
    let mut out = vec![join(&scope)];
    for base in [package, ""] {
        let candidate = join(base);
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// What each module's `use` declarations bind: per module, each bound name
/// with the identities its path may name.
struct DeriveImports {
    packages: HashSet<String>,
    modules: HashSet<String>,
    by_module: HashMap<String, Vec<(String, Vec<String>)>>,
    /// The full path of every type-namespace item (struct, enum, alias,
    /// trait), so a module's own name shadows a same-named type elsewhere.
    declared: HashSet<String>,
}

impl DeriveImports {
    fn of(parsed: &SourceFile) -> Self {
        let packages: HashSet<String> = dependency_packages(&parsed.items).into_iter().collect();
        let modules = flatten_active_items_with_modules(&parsed.items)
            .into_iter()
            .filter_map(|(module, item)| match &item.kind {
                ItemKind::Mod(decl) => Some(TyId::new(&module, &decl.name.name).path),
                _ => None,
            })
            .collect();
        let declared = flatten_active_items_with_modules(&parsed.items)
            .into_iter()
            .filter_map(|(module, item)| match &item.kind {
                ItemKind::Struct(d) => Some(TyId::new(&module, &d.name.name).path),
                ItemKind::Enum(d) => Some(TyId::new(&module, &d.name.name).path),
                ItemKind::TypeAlias(d) => Some(TyId::new(&module, &d.name.name).path),
                ItemKind::Trait(d) => Some(TyId::new(&module, &d.name.name).path),
                _ => None,
            })
            .collect();
        let mut by_module: HashMap<String, Vec<(String, Vec<String>)>> = HashMap::new();
        for decl in &parsed.uses {
            let gossamer_ast::UseTarget::Module(target) = &decl.target else { continue };
            if decl.glob {
                continue;
            }
            let module = decl.module.join("::");
            let package = package_of(&packages, &module);
            let target: Vec<&str> = target.segments.iter().map(|s| s.name.as_str()).collect();
            let mut bound: Vec<(String, Vec<&str>)> = Vec::new();
            if let Some(entries) = &decl.list {
                for entry in entries {
                    let mut path = target.clone();
                    path.extend(entry.prefix.iter().map(|s| s.name.as_str()));
                    path.push(entry.name.name.as_str());
                    let name = entry.alias.as_ref().unwrap_or(&entry.name);
                    bound.push((name.name.clone(), path));
                }
            } else {
                let Some(last) = target.last() else { continue };
                let name = decl.alias.as_ref().map_or(*last, |alias| alias.name.as_str());
                bound.push((name.to_string(), target.clone()));
            }
            let entry = by_module.entry(module.clone()).or_default();
            for (name, path) in bound {
                entry.push((name, anchored_candidates(&module, package, path)));
            }
        }
        Self { packages, modules, by_module, declared }
    }
}

/// Each non-generic alias identity paired with the declaration identity it
/// stands for, following alias chains. A target resolves against the
/// alias's own module first and its package root after, which is how the
/// resolver reads a path a `use crate::{..}` brought into scope.
fn alias_identities(
    items: &[Item],
    declarations: &HashMap<String, Vec<&gossamer_ast::Type>>,
) -> HashMap<String, String> {
    let packages: HashSet<String> = dependency_packages(items).into_iter().collect();
    let mut raw: HashMap<String, Vec<String>> = HashMap::new();
    for (module, item) in flatten_active_items_with_modules(items) {
        let ItemKind::TypeAlias(decl) = &item.kind else { continue };
        let TypeKind::Path(path) = &decl.ty.kind else { continue };
        if !decl.generics.params.is_empty()
            || path.segments.iter().any(|segment| !segment.generics.is_empty())
        {
            continue;
        }
        let names = path.segments.iter().map(|s| s.name.name.as_str()).collect();
        raw.insert(
            TyId::new(&module, &decl.name.name).path,
            anchored_candidates(&module, package_of(&packages, &module), names),
        );
    }
    let mut out: HashMap<String, String> = HashMap::new();
    for _ in 0..MAX_ALIAS_DEPTH {
        let mut grew = false;
        for (alias, candidates) in &raw {
            if out.contains_key(alias) {
                continue;
            }
            let target = candidates.iter().find_map(|c| {
                if declarations.contains_key(c) { Some(c.clone()) } else { out.get(c).cloned() }
            });
            if let Some(target) = target {
                out.insert(alias.clone(), target);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    out
}

/// `admitted` plus every alias identity whose declaration it admits, so a
/// path through an alias resolves wherever the declaration's own would.
fn with_alias_identities(
    admitted: &HashSet<String>,
    aliases: &HashMap<String, String>,
) -> HashSet<String> {
    let mut out = admitted.clone();
    out.extend(
        aliases
            .iter()
            .filter(|(_, target)| admitted.contains(*target))
            .map(|(alias, _)| alias.clone()),
    );
    out
}

/// Each bare declaration name with the one declaration it names, or `None`
/// when several declarations share it.
fn unique_bare_declarations<'a>(
    declarations: &'a HashMap<String, Vec<&gossamer_ast::Type>>,
) -> HashMap<&'a str, Option<&'a str>> {
    let mut index: HashMap<&str, Option<&str>> = HashMap::new();
    for name in declarations.keys() {
        let bare = name.rsplit("::").next().unwrap_or(name);
        index
            .entry(bare)
            .and_modify(|seen| *seen = None)
            .or_insert(Some(name.as_str()));
    }
    index
}

/// The module a declaration identity sits in, `""` at the root.
fn owner_module(owner: &str) -> &str {
    owner.rsplit_once("::").map_or("", |(module, _)| module)
}

/// Type identities visible under bare and anchored names in `module`.
fn derive_names_in_scope(
    module: &str,
    admitted: &HashSet<String>,
    declarations: &HashMap<String, Vec<&gossamer_ast::Type>>,
    unique_bare: &HashMap<&str, Option<&str>>,
    imports: &DeriveImports,
) -> HashSet<String> {
    let mut visible = admitted.clone();
    // Inside a dependency `crate` names that package's root module.
    let package = package_of(&imports.packages, module);
    let package_prefix = format!("{package}::");
    for identity in admitted {
        let in_crate = if package.is_empty() { Some(identity.as_str()) } else { identity.strip_prefix(&package_prefix) };
        if let Some(relative) = in_crate {
            visible.insert(format!("crate::{relative}"));
        }
        let mut scope = module.to_string();
        let mut anchor = "self::".to_string();
        loop {
            let prefix = if scope.is_empty() { String::new() } else { format!("{scope}::") };
            if let Some(relative) = identity.strip_prefix(&prefix) {
                visible.insert(format!("{anchor}{relative}"));
                if scope == module && relative.contains("::") {
                    visible.insert(relative.to_string());
                }
            }
            if scope.is_empty() { break; }
            scope = scope.rsplit_once("::").map_or_else(String::new, |(parent, _)| parent.to_string());
            anchor = if anchor == "self::" { "super::".to_string() } else { format!("super::{anchor}") };
        }
    }
    for declaration in declarations.keys() {
        let bare = declaration.rsplit("::").next().unwrap_or(declaration);
        let local = TyId::new(module, bare).path;
        let resolved = if declarations.contains_key(&local) {
            Some(local.as_str())
        } else if imports.declared.contains(&local) {
            // The module's own alias or trait of this name hides the type.
            None
        } else if declarations.contains_key(bare) {
            Some(bare)
        } else {
            unique_bare.get(bare).copied().flatten()
        };
        if resolved.is_some_and(|name| admitted.contains(name)) {
            visible.insert(bare.to_string());
        } else {
            visible.remove(bare);
        }
    }
    // An import binds its name to what its path resolves to, whatever else
    // shares the bare name; an imported module lends its name as a prefix.
    for (bound, candidates) in imports.by_module.get(module).into_iter().flatten() {
        if candidates.iter().any(|c| admitted.contains(c)) {
            visible.insert(bound.clone());
        } else if candidates.iter().any(|c| declarations.contains_key(c)) {
            visible.remove(bound);
        }
        for candidate in candidates.iter().filter(|c| imports.modules.contains(*c)) {
            let prefix = format!("{candidate}::");
            for identity in admitted {
                if let Some(relative) = identity.strip_prefix(&prefix) {
                    visible.insert(format!("{bound}::{relative}"));
                }
            }
        }
    }
    visible
}

/// The greatest set of `field_tys` names whose every field `admits` given the
/// set itself, plus `seeds`. Every candidate starts admitted and a pass takes
/// away the ones a field disproves, so a type that holds itself, or holds a
/// type that holds it back, settles in the set when nothing else rules it
/// out; admitting one name at a time would leave every such cycle waiting on
/// itself.
fn greatest_field_fixpoint(
    field_tys: &HashMap<String, Vec<&gossamer_ast::Type>>,
    type_params: &HashMap<String, HashSet<String>>,
    aliases: &HashMap<String, String>,
    imports: &DeriveImports,
    seeds: &HashSet<String>,
    admits: impl Fn(&gossamer_ast::Type, &HashSet<String>) -> bool,
) -> HashSet<String> {
    let unique_bare = unique_bare_declarations(field_tys);
    let mut admitted: HashSet<String> = field_tys.keys().cloned().collect();
    admitted.extend(seeds.iter().cloned());
    loop {
        // Every declaration of one module sees the same names, so a pass
        // builds each module's scope once.
        let mut scopes: HashMap<&str, HashSet<String>> = HashMap::new();
        let mut disproven: Vec<String> = Vec::new();
        for name in admitted.iter().filter(|name| !seeds.contains(*name)) {
            let module = owner_module(name);
            let visible = scopes.entry(module).or_insert_with(|| {
                derive_names_in_scope(
                    module,
                    &with_alias_identities(&admitted, aliases),
                    field_tys,
                    &unique_bare,
                    imports,
                )
            });
            // A field of the type's own parameter compares as whatever
            // instantiates it: the synthesized methods are generic too.
            let with_params;
            let reachable = match type_params.get(name) {
                Some(params) => {
                    let mut names = visible.clone();
                    names.extend(params.iter().cloned());
                    with_params = names;
                    &with_params
                }
                None => &*visible,
            };
            if !field_tys
                .get(name)
                .is_some_and(|tys| tys.iter().all(|ty| admits(ty, reachable)))
            {
                disproven.push(name.clone());
            }
        }
        if disproven.is_empty() {
            return admitted;
        }
        for name in disproven {
            admitted.remove(&name);
        }
    }
}

/// Marker the synthesizer pushes for the `Display` spelling of the
/// structural rendering. `#[derive(..)]` never names it, so it cannot
/// collide with a written attribute.
const IMPLICIT_DISPLAY: &str = "__ImplicitDisplay";

/// Method names the structural rendering is emitted under for this derive
/// set: `fmt` is the `Debug` channel (`{:?}`) and `to_string` the `Display`
/// one (`{}`). Both render the same text.
fn rendering_method_names(derives: &[String]) -> Vec<&'static str> {
    let mut names = Vec::new();
    if derives.iter().any(|d| d == "Debug") {
        names.push("fmt");
    }
    if derives.iter().any(|d| d == IMPLICIT_DISPLAY) {
        names.push("to_string");
    }
    names
}

/// Placeholder a synthesized rendering uses for one field of type `ty` on
/// `method`'s channel.
///
/// A scalar keeps `{:?}` on both channels, which is what makes a float field
/// carry its fractional part and a `char` its quoting. A struct or enum field
/// shows through its own rendering for the channel, so `{}` reaches the
/// field's `impl Display` and `{:?}` its `impl Debug`.
fn field_placeholder(
    method: &str,
    ty: &gossamer_ast::Type,
    aliases: &HashMap<String, gossamer_ast::Type>,
) -> &'static str {
    if is_json_value_ty(ty) {
        return "{}";
    }
    if method == "fmt" || ty_head_is_scalar(ty, aliases, 0) {
        "{:?}"
    } else {
        "{}"
    }
}

/// The placeholder and argument that render one field of a synthesized
/// `method` (`fmt` or `to_string`), given the expression reading it.
///
/// A field whose type is one of the declaration's own type parameters is a
/// `String` or `char` at some instantiations and must read quoted there, as a
/// field of that declared type does, so it renders through the
/// `__gos_field_*` builtin that decides per instantiation.
fn field_render(
    method: &str,
    ty: &gossamer_ast::Type,
    aliases: &HashMap<String, gossamer_ast::Type>,
    params: &HashSet<String>,
    value: &str,
) -> (&'static str, String) {
    let bare_param = matches!(&ty.kind, TypeKind::Path(path)
        if path.segments.len() == 1
            && path.segments[0].generics.is_empty()
            && params.contains(&path.segments[0].name.name));
    if bare_param {
        let builtin = if method == "fmt" {
            "__gos_field_debug"
        } else {
            "__gos_field_display"
        };
        return ("{}", format!("{builtin}({value})"));
    }
    (field_placeholder(method, ty, aliases), value.to_string())
}

/// Whether `ty`'s head names a scalar, expanding transparent aliases so a
/// `type Meters = f64` field reads as the `f64` it stands for. `depth`
/// bounds that expansion, per [`MAX_ALIAS_DEPTH`].
fn ty_head_is_scalar(
    ty: &gossamer_ast::Type,
    aliases: &HashMap<String, gossamer_ast::Type>,
    depth: u32,
) -> bool {
    let Some(name) = type_head_name(ty) else {
        return false;
    };
    if is_scalar_fmt_name(name) {
        return true;
    }
    match aliases.get(name) {
        Some(target) if depth < MAX_ALIAS_DEPTH => ty_head_is_scalar(target, aliases, depth + 1),
        _ => false,
    }
}

/// Types for which the user already wrote a method named `method` (in an
/// inherent or trait `impl`), so the synthesizer must not emit a conflicting
/// structural one.
fn types_with_user_method(parsed: &SourceFile, method: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        if let ItemKind::Impl(decl) = &item.kind
            && let Some(name) = type_head_name(&decl.self_ty)
            && decl
                .items
                .iter()
                .any(|i| matches!(i, gossamer_ast::ImplItem::Fn(f) if f.name.name == method))
        {
            out.insert(TyId::new(&module, name).path);
        }
    }
    out
}

/// Types the source implements `Iterator` for, whose `min` and `max` are the
/// iterator's terminals rather than the two-value order methods.
fn types_with_iterator_impl(parsed: &SourceFile) -> HashSet<String> {
    let mut out = HashSet::new();
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        if let ItemKind::Impl(decl) = &item.kind
            && impl_trait_head(decl) == Some("Iterator")
            && let Some(name) = type_head_name(&decl.self_ty)
        {
            out.insert(TyId::new(&module, name).path);
        }
    }
    out
}

/// Markers asking for an ordered type's two-value `min`, `max`, and `clamp`,
/// each with the method it stands for.
const ORDER_METHODS: [(&str, &str); 3] = [
    ("min", "__OrderMin"),
    ("max", "__OrderMax"),
    ("clamp", "__OrderClamp"),
];

/// The two-value order methods `derives` asks for, written against the type's
/// `cmp`, with the ties Rust's `Ord` gives them: `min` keeps `self` and `max`
/// takes `other` when the two are equal, and `clamp` refuses bounds out of
/// order.
fn emit_order_methods(out: &mut String, self_ty: &str, derives: &[String]) {
    let has = |marker: &str| derives.iter().any(|d| d == marker);
    if has("__OrderMin") {
        out.push_str(&format!(
            "    fn min(self, other: {self_ty}) -> {self_ty} {{ if self.cmp(other) <= 0 {{ self }} else {{ other }} }}\n"
        ));
    }
    if has("__OrderMax") {
        out.push_str(&format!(
            "    fn max(self, other: {self_ty}) -> {self_ty} {{ if self.cmp(other) > 0 {{ self }} else {{ other }} }}\n"
        ));
    }
    if has("__OrderClamp") {
        out.push_str(&format!(
            "    fn clamp(self, lo: {self_ty}, hi: {self_ty}) -> {self_ty} {{\n        if lo.cmp(hi) > 0 {{ panic(\"clamp: the lower bound is above the upper bound\") }}\n        if self.cmp(lo) < 0 {{ return lo }}\n        if self.cmp(hi) > 0 {{ return hi }}\n        self\n    }}\n"
        ));
    }
}

/// Trait an `impl` header names, if it names one.
fn impl_trait_head(decl: &gossamer_ast::ImplDecl) -> Option<&str> {
    decl.trait_ref
        .as_ref()
        .and_then(|bound| bound.path.segments.last())
        .map(|segment| segment.name.name.as_str())
}

/// Types whose `{}` rendering the source already supplies. Both rendering
/// contracts declare `fn fmt`, so the `impl` header is what tells the two
/// apart: a `fmt` under `impl Display for T` is the `Display` channel, and
/// a `to_string` in any block is the same channel under the name every
/// caller reaches it by.
fn types_with_user_display(parsed: &SourceFile) -> HashSet<String> {
    let mut out = types_with_user_method(parsed, "to_string");
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        if let ItemKind::Impl(decl) = &item.kind
            && impl_trait_head(decl) == Some("Display")
            && let Some(name) = type_head_name(&decl.self_ty)
            && decl
                .items
                .iter()
                .any(|i| matches!(i, gossamer_ast::ImplItem::Fn(f) if f.name.name == "fmt"))
        {
            out.insert(TyId::new(&module, name).path);
        }
    }
    out
}

/// Types whose `{:?}` rendering the source already supplies: a `fmt` in
/// any block other than the one that names `Display`.
fn types_with_user_debug(parsed: &SourceFile) -> HashSet<String> {
    let mut out = HashSet::new();
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        if let ItemKind::Impl(decl) = &item.kind
            && impl_trait_head(decl) != Some("Display")
            && let Some(name) = type_head_name(&decl.self_ty)
            && decl
                .items
                .iter()
                .any(|i| matches!(i, gossamer_ast::ImplItem::Fn(f) if f.name.name == "fmt"))
        {
            out.insert(TyId::new(&module, name).path);
        }
    }
    out
}

/// Qualified identities of the types that have a `default()`: a `#[derive(Default)]`,
/// an `impl Default`, or an inherent `fn default`.
fn types_with_default(parsed: &SourceFile) -> HashSet<String> {
    let mut out = types_with_user_method(parsed, "default");
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        let (attrs, name) = match &item.kind {
            ItemKind::Struct(decl) => (&item.attrs, &decl.name.name),
            ItemKind::Enum(decl) => (&item.attrs, &decl.name.name),
            _ => continue,
        };
        let every_field_defaulted =
            matches!(&item.kind, ItemKind::Struct(decl) if every_field_defaulted(decl));
        if every_field_defaulted || derive_list(attrs).iter().any(|d| d == "Default") {
            out.insert(TyId::new(&module, name).path);
        }
    }
    out
}

/// Whether every field of a named struct declares a default, which gives
/// the struct a `default()` of its own: `T {}` builds it.
pub(crate) fn every_field_defaulted(decl: &StructDecl) -> bool {
    matches!(&decl.body, StructBody::Named(fields)
        if !fields.is_empty() && fields.iter().all(|f| f.default.is_some()))
}

/// A field's zero value for `#[derive(Default)]`, or `None` when a user
/// type it reaches has no `default()` to call.
fn checked_default_literal(kind: &FieldKind, with_default: &HashSet<String>) -> Option<String> {
    match kind {
        FieldKind::Struct(ty) | FieldKind::Enum(ty) => {
            with_default.contains(&ty.path).then(|| kind.default_literal())
        }
        FieldKind::Tuple(elems) => {
            let parts: Option<Vec<String>> = elems
                .iter()
                .map(|e| checked_default_literal(e, with_default))
                .collect();
            Some(format!("({})", parts?.join(", ")))
        }
        _ => Some(kind.default_literal()),
    }
}

/// The zero value of a field of type `ty` declared in `module`, or `None`
/// when it has none. A container is empty whatever it holds, so `Option`,
/// `Vec`, a slice, and `Map` fill without looking at their element type;
/// anything else is the zero value of its field kind.
fn field_default_literal(
    ty: &gossamer_ast::Type,
    module: &str,
    structs: &StructIdentities,
    aliases: &HashMap<String, gossamer_ast::Type>,
    with_default: &HashSet<String>,
) -> Option<String> {
    match &ty.kind {
        gossamer_ast::TypeKind::Slice(_) => return Some("Vec::from([])".to_string()),
        gossamer_ast::TypeKind::Tuple(elems) if !elems.is_empty() => {
            let parts: Option<Vec<String>> = elems
                .iter()
                .map(|e| field_default_literal(e, module, structs, aliases, with_default))
                .collect();
            return Some(format!("({})", parts?.join(", ")));
        }
        gossamer_ast::TypeKind::Array { elem, len } => {
            let elem = field_default_literal(elem, module, structs, aliases, with_default)?;
            let mut printer = gossamer_ast::Printer::new();
            printer.print_expr(len);
            return Some(format!("[{elem}; {}]", printer.finish()));
        }
        gossamer_ast::TypeKind::Path(path) if path.segments.len() == 1 => {
            let segment = &path.segments[0];
            match (segment.name.name.as_str(), segment.generics.len()) {
                ("Option", 1) => return Some("None".to_string()),
                ("Vec", 1) => return Some("Vec::from([])".to_string()),
                ("Map", 2) => return Some("Map::new()".to_string()),
                (name, 0) => {
                    // A newtype is a distinct type over its representation, so
                    // its zero value is the representation's, converted in.
                    if let Some(repr) = structs.newtype(module, name)
                        && !matches!(&repr.kind, gossamer_ast::TypeKind::Path(p)
                            if p.segments.last().is_some_and(|seg| seg.name.name == name))
                    {
                        let inner =
                            field_default_literal(repr, module, structs, aliases, with_default)?;
                        // A bare numeric literal reads as `i64` / `f64`; a newtype over
                        // another width converts only from that width.
                        if let gossamer_ast::TypeKind::Path(p) = &repr.kind
                            && let [seg] = p.segments.as_slice()
                            && is_numeric_scalar(&seg.name.name)
                        {
                            return Some(format!("({inner} as {}).into()", seg.name.name));
                        }
                        return Some(format!("({inner}).into()"));
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    let kind = FieldKind::from_type(ty, module, structs, aliases)?;
    checked_default_literal(&kind, with_default)
}

/// Whether `name` is a primitive integer or float type.
fn is_numeric_scalar(name: &str) -> bool {
    matches!(
        name,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
    )
}

/// The first field of a `#[derive(Default)]` struct that the derive cannot
/// fill, with the type that lacks a zero value.
pub(crate) fn derive_default_gap(
    decl: &StructDecl,
    module: &str,
    structs: &StructIdentities,
    aliases: &HashMap<String, gossamer_ast::Type>,
    with_default: &HashSet<String>,
) -> Option<(String, String)> {
    // A field with a declared default is built from it, so it needs no zero value.
    let fields: Vec<(String, &gossamer_ast::Type)> = match &decl.body {
        StructBody::Named(fields) => fields
            .iter()
            .filter(|f| f.default.is_none())
            .map(|f| (f.name.name.clone(), &f.ty))
            .collect(),
        StructBody::Tuple(fields) => fields
            .iter()
            .enumerate()
            .map(|(i, f)| (i.to_string(), &f.ty))
            .collect(),
        StructBody::Unit => Vec::new(),
    };
    for (field, ty) in fields {
        let written = {
            let mut printer = gossamer_ast::Printer::new();
            printer.print_type(ty);
            printer.finish()
        };
        if field_default_literal(ty, module, structs, aliases, with_default).is_none() {
            return Some((field, written));
        }
    }
    None
}

/// `#[derive(Default)]` on a struct a field of which has no zero value,
/// reported at the struct: the derive would otherwise be skipped and the
/// first `S::default()` would fail to resolve.
pub(crate) fn derive_default_diags(sf: &SourceFile) -> Vec<ParseDiagnostic> {
    let structs = struct_identities(sf);
    let aliases = alias_targets(&sf.items);
    let with_default = types_with_default(sf);
    let mut out = Vec::new();
    for (module, item) in flatten_active_items_with_modules(&sf.items) {
        let ItemKind::Struct(decl) = &item.kind else {
            continue;
        };
        if !decl.generics.params.is_empty()
            || !derive_list(&item.attrs).iter().any(|d| d == "Default")
        {
            continue;
        }
        if let Some((field, ty)) =
            derive_default_gap(decl, &module, &structs, &aliases, &with_default)
        {
            out.push(ParseDiagnostic::new(
                crate::diagnostic::ParseError::DeriveDefaultField {
                    ty: decl.name.name.clone(),
                    field,
                    field_ty: ty,
                },
                item.span,
            ));
        }
    }
    out
}

/// The types a derive pass found to render, compare by value, and order.
#[derive(Debug, Default, Clone)]
pub struct AdmittedTypes {
    /// Types `{}` and `{:?}` render structurally.
    pub formattable: HashSet<String>,
    /// Types `==` compares field by field.
    pub comparable: HashSet<String>,
    /// Types `<` orders field by field.
    pub orderable: HashSet<String>,
}

/// Synthesizes `impl` blocks for the `#[derive(...)]` traits, plus a
/// structural `fmt` for every struct / enum that is formattable but has no
/// `fmt` of its own, so `{}` / `{:?}` lowers on the compiled tiers exactly as
/// it renders on the VM. Returns the appended source.
#[must_use]
pub fn synthesize_derive_impls(parsed: &SourceFile) -> String {
    synthesize_derive_impls_with(parsed, &AdmittedTypes::default()).0
}

/// [`synthesize_derive_impls`] for a tree whose fields may name types
/// declared outside it, `outside` holding the ones of those that render,
/// compare, and order. Also answers what this tree's own types admit.
#[allow(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "linear orchestration: collect names, fields, formattable + comparable sets, then emit"
)]
#[must_use]
pub fn synthesize_derive_impls_with(
    parsed: &SourceFile,
    outside: &AdmittedTypes,
) -> (String, AdmittedTypes) {
    let with_default = types_with_default(parsed);
    let struct_names = struct_identities(parsed);
    let aliases = alias_targets(&parsed.items);
    let user_fmt = types_with_user_debug(parsed);
    let user_to_string = types_with_user_display(parsed);
    let user_eq = types_with_user_method(parsed, "eq");
    let user_default = types_with_user_method(parsed, "default");
    let user_cmp = types_with_user_method(parsed, "cmp");
    let user_order_methods: Vec<HashSet<String>> = ORDER_METHODS
        .iter()
        .map(|(method, _)| types_with_user_method(parsed, method))
        .collect();
    let iterators = types_with_iterator_impl(parsed);

    // Field types per struct / enum, used to grow the `formattable` set,
    // paired with the declaration's own type-parameter names.
    let mut field_tys: HashMap<String, Vec<&gossamer_ast::Type>> = HashMap::new();
    let mut type_params: HashMap<String, HashSet<String>> = HashMap::new();
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        match &item.kind {
            ItemKind::Struct(decl) => {
                let tys: Vec<&gossamer_ast::Type> = match &decl.body {
                    StructBody::Named(fields) => fields.iter().map(|f| &f.ty).collect(),
                    StructBody::Tuple(fields) => fields.iter().map(|f| &f.ty).collect(),
                    StructBody::Unit => Vec::new(),
                };
                field_tys.insert(TyId::new(&module, &decl.name.name).path, tys);
                type_params.insert(TyId::new(&module, &decl.name.name).path, param_name_set(&decl.generics));
            }
            ItemKind::Enum(decl) => {
                field_tys.insert(
                    TyId::new(&module, &decl.name.name).path,
                    decl.variants.iter().flat_map(variant_fields).collect(),
                );
                type_params.insert(TyId::new(&module, &decl.name.name).path, param_name_set(&decl.generics));
            }
            _ => {}
        }
    }
    // A type ends up with a `{:?}` rendering if the user wrote one or a
    // `#[derive(Debug)]` requests one; seed the formattable set with those,
    // then grow it to the fixpoint of types whose every field is a scalar or
    // an already-formattable type. A `Display` of the user's own covers `{}`
    // only, so it seeds nothing: such a type's structural `{:?}` still needs
    // every field to render. A struct/enum reaches a `fmt` only if all its fields actually
    // render - so a field referencing a non-formattable type (or a container)
    // never produces a `format!("{}", field)` the compiled tiers cannot lower.
    let mut formattable: HashSet<String> = HashSet::new();
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        let derives = derive_list(&item.attrs);
        let name = match &item.kind {
            ItemKind::Struct(d)
                if matches!(&d.body, StructBody::Named(_) | StructBody::Tuple(_)) =>
            {
                Some(TyId::new(&module, &d.name.name).path)
            }
            ItemKind::Enum(d) => Some(TyId::new(&module, &d.name.name).path),
            _ => None,
        };
        if let Some(n) = name
            && (derives.iter().any(|d| d == "Debug") || user_fmt.contains(&n))
        {
            formattable.insert(n.clone());
        }
    }
    formattable.extend(outside.formattable.iter().cloned());
    // A type reaches its own `fmt` through the cycle it sits in, and the
    // cycle is as often between two declarations as within one: an
    // expression that holds a query and a query that holds expressions each
    // render only if the other does. Admitting one name at a time, with only
    // that name assumed, settles a self-reference and deadlocks a mutual one
    // - each half waits for the half that is waiting for it. So every
    // candidate starts admitted and the pass takes away the ones a field
    // disproves, which reaches the same answer for a self-cycle and the right
    // one for a cycle of any width.
    let mut candidates: HashSet<String> = field_tys.keys().cloned().collect();
    for name in &formattable {
        candidates.remove(name);
    }
    let unique_bare = unique_bare_declarations(&field_tys);
    let alias_ids = alias_identities(&parsed.items, &field_tys);
    let imports = DeriveImports::of(parsed);
    loop {
        let mut reachable = formattable.clone();
        reachable.extend(candidates.iter().cloned());
        // Every declaration of one module sees the same names, so a pass
        // builds each module's scope once.
        let mut scopes: HashMap<&str, HashSet<String>> = HashMap::new();
        let mut disproven: Vec<String> = Vec::new();
        for name in &candidates {
            let module = owner_module(name);
            let visible = scopes.entry(module).or_insert_with(|| {
                derive_names_in_scope(
                    module,
                    &with_alias_identities(&reachable, &alias_ids),
                    &field_tys,
                    &unique_bare,
                    &imports,
                )
            });
            let params = type_params.get(name).cloned().unwrap_or_default();
            if !field_tys.get(name).is_some_and(|tys| {
                tys.iter()
                    .all(|ty| ty_is_renderable(ty, visible, &params, &aliases))
            }) {
                disproven.push(name.clone());
            }
        }
        if disproven.is_empty() {
            break;
        }
        for name in disproven {
            candidates.remove(&name);
        }
    }
    formattable.extend(candidates);

    // The structs / enums that compare by value structurally on every tier:
    // a type is comparable when every field is a scalar / String, an alias or
    // newtype of one, or a comparable nested type. A type whose `eq` is the
    // user's own or an explicit derive's has one whatever its fields, so it
    // is comparable as a field too. This drives automatic `eq` / `cmp`
    // synthesis, so `==` / `<` work on a plain `struct Point { x, y }` with no
    // `#[derive(...)]` - exactly as they already do on tuples.
    let explicit_with = |names: &[&str]| -> HashSet<String> {
        flatten_active_items_with_modules(&parsed.items)
            .into_iter()
            .filter(|(_, item)| derive_list(&item.attrs).iter().any(|d| names.contains(&d.as_str())))
            .filter_map(|(module, item)| match &item.kind {
                ItemKind::Struct(d) => Some(TyId::new(&module, &d.name.name).path),
                ItemKind::Enum(d) => Some(TyId::new(&module, &d.name.name).path),
                _ => None,
            })
            .collect()
    };
    let mut eq_seeds = explicit_with(&["PartialEq", "Eq"]);
    eq_seeds.extend(user_eq.iter().cloned());
    eq_seeds.extend(outside.comparable.iter().cloned());
    // The `math::big` integers are numbers: both compare, and `Int` orders.
    // A bare `Int` / `Uint` names one only where the program declares no
    // type of that name.
    let declared: HashSet<String> = flatten_active_items_with_modules(&parsed.items)
        .into_iter()
        .filter_map(|(_, item)| match &item.kind {
            ItemKind::Struct(d) => Some(d.name.name.clone()),
            ItemKind::Enum(d) => Some(d.name.name.clone()),
            ItemKind::TypeAlias(d) => Some(d.name.name.clone()),
            _ => None,
        })
        .collect();
    let big_integers = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .flat_map(|leaf| {
                let bare = (!declared.contains(*leaf)).then(|| (*leaf).to_string());
                [format!("big::{leaf}"), format!("math::big::{leaf}")]
                    .into_iter()
                    .chain(bare)
            })
            .collect()
    };
    eq_seeds.extend(big_integers(&["Int", "Uint"]));
    let every_alias = alias_candidates(&parsed.items);
    let comparable = greatest_field_fixpoint(&field_tys, &type_params, &alias_ids, &imports, &eq_seeds, |ty, set| {
        ty_is_comparable(ty, set, &every_alias, 0)
    });

    // Ordered types (drives `cmp`): an order is a choice a type declares, by
    // `#[derive(PartialOrd, Ord)]` or a `cmp` of its own, so only those carry
    // one. Equality stays structural for every comparable type. A derived
    // order whose field has none is refused by the type checker.
    // The standard library's own value types, written as Gossamer wrappers,
    // keep the field-by-field order they have always had.
    let mut derived_order = explicit_with(&["PartialOrd", "Ord"]);
    derived_order.extend(
        field_tys
            .keys()
            .filter(|name| name.rsplit("::").next().is_some_and(|leaf| leaf.starts_with("__gos_")))
            .cloned(),
    );
    let mut cmp_seeds: HashSet<String> = user_cmp.iter().cloned().collect();
    cmp_seeds.extend(outside.orderable.iter().cloned());
    cmp_seeds.extend(big_integers(&["Int"]));
    let derived_fields: HashMap<String, Vec<&gossamer_ast::Type>> = field_tys
        .iter()
        .filter(|(name, _)| derived_order.contains(*name) && !cmp_seeds.contains(*name))
        .map(|(name, tys)| (name.clone(), tys.clone()))
        .collect();
    let orderable = greatest_field_fixpoint(&derived_fields, &type_params, &alias_ids, &imports, &cmp_seeds, |ty, set| {
        ty_is_orderable(ty, set, &every_alias, 0)
    });

    let mut out = String::new();
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        let mut derives = derive_list(&item.attrs);
        // Synthesize a structural `fmt` for every formattable struct / enum that
        // lacks one, so `{}` / `{:?}` lowers on the compiled tiers exactly as it
        // renders on the VM.
        let implicit_target = match &item.kind {
            ItemKind::Struct(d) => Some(TyId::new(&module, &d.name.name).path),
            ItemKind::Enum(d) => Some(TyId::new(&module, &d.name.name).path),
            _ => None,
        };
        if let Some(tn) = &implicit_target
            && formattable.contains(tn)
            && !derives.iter().any(|d| d == "Debug")
        {
            derives.push("Debug".to_string());
        }
        // `Display` and `Debug` are separate channels: `{}` reaches
        // `to_string` and `{:?}` reaches `fmt`. A type with no `impl Display`
        // still shows through `{}`, so it carries the structural rendering
        // under that spelling too.
        if let Some(tn) = &implicit_target
            && formattable.contains(tn)
        {
            derives.push(IMPLICIT_DISPLAY.to_string());
        }
        // A method the source already supplies is never re-emitted, whatever
        // a `#[derive(..)]` asks for: one name, one body.
        if let Some(tn) = &implicit_target {
            if user_fmt.contains(tn) {
                derives.retain(|d| d != "Debug");
            }
            if user_to_string.contains(tn) {
                derives.retain(|d| d != IMPLICIT_DISPLAY);
            }
        }
        // Synthesize `eq` / `cmp` for every by-value-comparable struct / enum
        // that has no user-written one, so structural `==` and `<` work with no
        // `#[derive(...)]`. The synthesized methods key off the same `PartialEq`
        // / `Ord` markers an explicit derive uses, so the two paths never
        // double-emit.
        // A struct whose every field declares a default has a `default()`
        // that builds `T {}`, unless the source writes one.
        if let ItemKind::Struct(decl) = &item.kind
            && every_field_defaulted(decl)
            && !user_default.contains(&TyId::new(&module, &decl.name.name).path)
            && !derives.iter().any(|d| d == "Default")
        {
            derives.push("Default".to_string());
        }
        if let Some(tn) = &implicit_target {
            if comparable.contains(tn)
                && !user_eq.contains(tn)
                && !derives.iter().any(|d| d == "PartialEq" || d == "Eq")
            {
                derives.push("PartialEq".to_string());
            }
            if orderable.contains(tn)
                && !user_cmp.contains(tn)
                && !derives.iter().any(|d| d == "Ord" || d == "PartialOrd")
            {
                derives.push("Ord".to_string());
            }
            // A derived order over a field with none has no `cmp` to build
            // from; the type checker refuses the derive itself.
            if !orderable.contains(tn) {
                derives.retain(|d| d != "Ord" && d != "PartialOrd");
            }
            // An ordered type takes the two-value `min` / `max` / `clamp` an
            // integer has, unless it writes its own or is an iterator.
            if (orderable.contains(tn) || user_cmp.contains(tn)) && !iterators.contains(tn) {
                for ((_, marker), user) in ORDER_METHODS.iter().zip(&user_order_methods) {
                    if !user.contains(tn) {
                        derives.push((*marker).to_string());
                    }
                }
            }
        }
        if derives.is_empty() {
            continue;
        }
        match &item.kind {
            ItemKind::Struct(decl) => match &decl.body {
                StructBody::Named(fields) => {
                    let ty = TyId::new(&module, &decl.name.name);
                    emit_struct_derive_impl(
                        &mut out,
                        decl,
                        &ty,
                        fields,
                        &derives,
                        (&struct_names, &with_default),
                        &aliases,
                    );
                }
                StructBody::Tuple(fields) => {
                    let ty = TyId::new(&module, &decl.name.name);
                    emit_tuple_struct_derive_impl(
                        &mut out,
                        decl,
                        &ty,
                        fields,
                        &derives,
                        (&struct_names, &with_default),
                        &aliases,
                    );
                }
                // A unit struct carries no fields, so it takes the same
                // derived bodies an empty named struct takes: every pair of
                // values is equal, and every rendering is the bare shape.
                StructBody::Unit => {
                    let ty = TyId::new(&module, &decl.name.name);
                    emit_struct_derive_impl(
                        &mut out,
                        decl,
                        &ty,
                        &[],
                        &derives,
                        (&struct_names, &with_default),
                        &aliases,
                    );
                }
            },
            ItemKind::Enum(decl) => {
                let ty = TyId::new(&module, &decl.name.name);
                emit_enum_derive_impl(&mut out, decl, &ty, &derives, &aliases);
            }
            _ => {}
        }
    }
    emit_comparators(&mut out, parsed, &user_cmp, &orderable);
    (
        out,
        AdmittedTypes {
            formattable,
            comparable,
            orderable,
        },
    )
}

/// Emits one comparator per ordered type, under the prefix that says
/// whether the source wrote the order or the compiler synthesized it.
fn emit_comparators(
    out: &mut String,
    parsed: &SourceFile,
    user_cmp: &HashSet<String>,
    orderable: &HashSet<String>,
) {
    let searches = searches_sorted_sequences(parsed);
    for (module, item) in flatten_active_items_with_modules(&parsed.items) {
        let (name, generics) = match &item.kind {
            ItemKind::Struct(decl) => (&decl.name.name, &decl.generics),
            ItemKind::Enum(decl) => (&decl.name.name, &decl.generics),
            _ => continue,
        };
        let identity = TyId::new(&module, name);
        let prefix = if user_cmp.contains(&identity.path) {
            USER_COMPARATOR_PREFIX
        } else if orderable.contains(&identity.path) {
            STRUCTURAL_COMPARATOR_PREFIX
        } else {
            continue;
        };
        let ty = TyId::new(&module, name);
        let params: Vec<&str> = generics
            .params
            .iter()
            .filter_map(|p| match p {
                gossamer_ast::GenericParam::Type { name, .. } => Some(name.name.as_str()),
                _ => None,
            })
            .collect();
        let (gen_decl, self_ty) = if params.is_empty() {
            (String::new(), ty.path.clone())
        } else {
            let args = format!("<{}>", params.join(", "));
            (args.clone(), format!("{}{args}", ty.path))
        };
        out.push_str(&format!(
            "// Comparator for {}, reaching the order the type carries.\n\
             fn {prefix}{}{gen_decl}(a: {self_ty}, b: {self_ty}) -> i64 {{ a.cmp(b) }}\n",
            ty.path, ty.symbol,
        ));
        // A search over a sorted sequence compares against a target rather
        // than ranking a pair, so it needs its own body. Monomorphic, since
        // the ordering call names it directly, and emitted only where the
        // program searches at all.
        if searches && params.is_empty() {
            let cmp = format!("{prefix}{}", ty.symbol);
            out.push_str(&format!(
                "\
fn {PARTITION_POINT_PREFIX}{sym}(xs: Vec<{self_ty}>, pivot: {self_ty}) -> i64 {{
    let mut lo = 0
    let mut hi = xs.len()
    while lo < hi {{
        let mid = (lo + hi) / 2
        if {cmp}(xs[mid], pivot) < 0 {{ lo = mid + 1 }} else {{ hi = mid }}
    }}
    lo
}}

fn {BINARY_SEARCH_PREFIX}{sym}(xs: Vec<{self_ty}>, target: {self_ty}) -> Option<i64> {{
    let at = {PARTITION_POINT_PREFIX}{sym}(xs, target)
    if at < xs.len() && {cmp}(xs[at], target) == 0 {{ Some(at) }} else {{ None }}
}}

fn {BINARY_SEARCH_RESULT_PREFIX}{sym}(xs: Vec<{self_ty}>, target: {self_ty}) -> Result<i64, i64> {{
    let at = {PARTITION_POINT_PREFIX}{sym}(xs, target)
    if at < xs.len() && {cmp}(xs[at], target) == 0 {{ Ok(at) }} else {{ Err(at) }}
}}
",
                sym = ty.symbol,
            ));
        }
    }
}

/// True when the source searches a sorted sequence, so the per-type search
/// bodies are worth emitting.
fn searches_sorted_sequences(parsed: &SourceFile) -> bool {
    struct Search {
        found: bool,
    }
    impl gossamer_ast::visitor::Visitor for Search {
        fn visit_expr(&mut self, expr: &gossamer_ast::Expr) {
            let searching = |name: &str| matches!(name, "binary_search" | "partition_point");
            match &expr.kind {
                gossamer_ast::ExprKind::Call { callee, .. }
                    if let gossamer_ast::ExprKind::Path(path) = &callee.kind
                        && path.segments.last().is_some_and(|s| searching(&s.name.name)) =>
                {
                    self.found = true;
                }
                gossamer_ast::ExprKind::MethodCall { name, args, .. }
                    if args.len() == 1 && searching(&name.name) =>
                {
                    self.found = true;
                }
                _ => {}
            }
            gossamer_ast::visitor::walk_expr(self, expr);
        }
    }
    let mut search = Search { found: false };
    for item in &parsed.items {
        gossamer_ast::visitor::walk_item(&mut search, item);
    }
    search.found
}



/// Iterator over the payload field types of an enum variant (empty for unit
/// variants), for the implicit-`fmt` formattability check.
fn variant_fields(v: &EnumVariant) -> impl Iterator<Item = &gossamer_ast::Type> {
    let tys: Vec<&gossamer_ast::Type> = match &v.body {
        StructBody::Unit => Vec::new(),
        StructBody::Tuple(fields) => fields.iter().map(|f| &f.ty).collect(),
        StructBody::Named(fields) => fields.iter().map(|f| &f.ty).collect(),
    };
    tys.into_iter()
}

/// The match pattern and the value-reconstruction for one enum variant,
/// binding each payload field to `{prefix}{i}` - e.g. for `V(a, b)` with prefix
/// `__s`: `("E::V(__s0, __s1)", "E::V(__s0, __s1)", ["__s0", "__s1"])`.
/// `(match pattern, construction expression, bindings)` for one variant.
///
/// A pattern names the type through the module path so it resolves from the
/// unit root where these bodies are spliced; a construction spells the type
/// as declared, which is the name every tier's constructor dispatch carries.
fn variant_shape(ty: &TyId, v: &EnumVariant, prefix: &str) -> (String, String, Vec<String>) {
    let vn = &v.name.name;
    let enum_name = ty.path.as_str();
    let ctor_name = ty.bare.as_str();
    match &v.body {
        StructBody::Unit => (
            format!("{enum_name}::{vn}"),
            format!("{ctor_name}::{vn}"),
            Vec::new(),
        ),
        StructBody::Tuple(fields) => {
            let binds: Vec<String> = (0..fields.len()).map(|i| format!("{prefix}{i}")).collect();
            let joined = binds.join(", ");
            (
                format!("{enum_name}::{vn}({joined})"),
                format!("{ctor_name}::{vn}({joined})"),
                binds,
            )
        }
        StructBody::Named(fields) => {
            let binds: Vec<String> = (0..fields.len()).map(|i| format!("{prefix}{i}")).collect();
            let pat: Vec<String> = fields
                .iter()
                .zip(&binds)
                .map(|(f, b)| format!("{}: {b}", f.name.name))
                .collect();
            (
                format!("{enum_name}::{vn} {{ {} }}", pat.join(", ")),
                format!("{ctor_name}::{vn} {{ {} }}", pat.join(", ")),
                binds,
            )
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one block per derived trait (clone/eq/cmp/debug/default); splitting scatters the emit"
)]
fn emit_enum_derive_impl(
    out: &mut String,
    decl: &EnumDecl,
    ty: &TyId,
    derives: &[String],
    aliases: &HashMap<String, gossamer_ast::Type>,
) {
    let name = ty.path.as_str();
    let has = |t: &str| derives.iter().any(|d| d == t);
    let want_clone = has("Clone");
    let want_eq = has("PartialEq") || has("Eq");
    let want_cmp = has("PartialOrd") || has("Ord");
    let want_default = has("Default");
    let render_methods = rendering_method_names(derives);
    let want_rendering = !render_methods.is_empty();
    let want_order = ORDER_METHODS.iter().any(|(_, marker)| has(marker));
    if !(want_clone || want_eq || want_cmp || want_default || want_rendering || want_order) {
        return;
    }
    // A generic enum's derived methods live on `impl<T> Name<T>`, the same
    // shape a generic struct's do. Emitted without the parameters, the
    // methods would not be found on any instantiation.
    let (gen_decl, self_ty) = enum_generics(decl, name);
    out.push_str(&format!(
        "// Auto-derived from #[derive(...)] for {name}.\n#[gos_synthesized]\nimpl{gen_decl} {self_ty} {{\n"
    ));
    let name = self_ty.as_str();
    if want_clone {
        out.push_str(&format!(
            "    fn clone(&self) -> {name} {{\n        match self {{\n"
        ));
        for v in &decl.variants {
            let (pat, recon, _) = variant_shape(ty, v, "__c");
            out.push_str(&format!("            {pat} => {recon},\n"));
        }
        out.push_str("        }\n    }\n");
    }
    let fieldless = decl
        .variants
        .iter()
        .all(|v| matches!(v.body, StructBody::Unit));
    if want_eq && fieldless {
        // Two values of an enum without payloads are equal exactly when
        // their discriminants are, which is one integer comparison.
        out.push_str(&format!(
            "    fn eq(&self, other: &{name}) -> bool {{ *self as i64 == other as i64 }}\n"
        ));
    } else if want_eq {
        // Nested single matches (a tuple `match (self, other)` over enum
        // variant patterns isn't reliably matched): match `self`'s variant,
        // then match `other` against the same variant inside the arm.
        out.push_str(&format!(
            "    fn eq(&self, other: &{name}) -> bool {{\n        match self {{\n"
        ));
        for v in &decl.variants {
            let (lpat, _, lbinds) = variant_shape(ty, v, "__a");
            let (rpat, _, rbinds) = variant_shape(ty, v, "__b");
            let cond = if lbinds.is_empty() {
                "true".to_string()
            } else {
                lbinds
                    .iter()
                    .zip(&rbinds)
                    .map(|(a, b)| format!("{a} == {b}"))
                    .collect::<Vec<_>>()
                    .join(" && ")
            };
            out.push_str(&format!(
                "            {lpat} => match other {{ {rpat} => {cond}, _ => false }},\n"
            ));
        }
        out.push_str("        }\n    }\n");
    }
    if want_cmp {
        // Order by variant declaration position first (rank), then compare
        // payloads of a same-rank pair lexicographically. Returns -1 / 0 / 1;
        // the operator routing tests `Type::cmp(a, b) <op> 0`.
        out.push_str(&format!("    fn cmp(&self, other: &{name}) -> i64 {{\n"));
        for (side, var) in [("self", "__rs"), ("other", "__ro")] {
            out.push_str(&format!("        let {var} = match {side} {{\n"));
            for (i, v) in decl.variants.iter().enumerate() {
                let vn = &v.name.name;
                let pat = match &v.body {
                    StructBody::Unit => format!("{name}::{vn}"),
                    StructBody::Tuple(fields) => {
                        let wilds = vec!["_"; fields.len()].join(", ");
                        format!("{name}::{vn}({wilds})")
                    }
                    StructBody::Named(_) => format!("{name}::{vn} {{ .. }}"),
                };
                out.push_str(&format!("            {pat} => {i},\n"));
            }
            out.push_str("        }\n");
        }
        out.push_str("        if __rs < __ro { return -1 }\n        if __rs > __ro { return 1 }\n");
        out.push_str("        match self {\n");
        for v in &decl.variants {
            let (lpat, _, lbinds) = variant_shape(ty, v, "__a");
            let (rpat, _, rbinds) = variant_shape(ty, v, "__b");
            if lbinds.is_empty() {
                out.push_str(&format!("            {lpat} => 0,\n"));
            } else {
                let field_tys: Vec<&gossamer_ast::Type> = match &v.body {
                    StructBody::Unit => Vec::new(),
                    StructBody::Tuple(fields) => fields.iter().map(|f| &f.ty).collect(),
                    StructBody::Named(fields) => fields.iter().map(|f| &f.ty).collect(),
                };
                let mut body = String::new();
                for ((a, b), field_ty) in lbinds.iter().zip(&rbinds).zip(field_tys) {
                    body.push_str(&derived_cmp_field(field_ty, a, b));
                }
                body.push('0');
                out.push_str(&format!(
                    "            {lpat} => match other {{\n                {rpat} => {{\n                {body}\n                }},\n                _ => 0,\n            }},\n"
                ));
            }
        }
        out.push_str("        }\n    }\n");
    }
    for render_method in &render_methods {
        out.push_str(&format!(
            "    fn {render_method}(&self) -> String {{\n        match self {{\n"
        ));
        let params = param_name_set(&decl.generics);
        for v in &decl.variants {
            let (pat, _, binds) = variant_shape(ty, v, "__d");
            let vn = &v.name.name;
            let arm = match &v.body {
                StructBody::Unit => format!("\"{vn}\""),
                StructBody::Tuple(payload) => {
                    let (holes, args): (Vec<&str>, Vec<String>) = payload
                        .iter()
                        .zip(&binds)
                        .map(|(f, bind)| field_render(render_method, &f.ty, aliases, &params, bind))
                        .unzip();
                    format!("format(\"{vn}({})\", {})", holes.join(", "), args.join(", "))
                }
                // A variant with no fields reads as it is written, `Name {}`.
                StructBody::Named(fields) if fields.is_empty() => format!("\"{vn} {{}}\""),
                StructBody::Named(fields) => {
                    let (parts, args): (Vec<String>, Vec<String>) = fields
                        .iter()
                        .zip(&binds)
                        .map(|(f, bind)| {
                            let (hole, arg) =
                                field_render(render_method, &f.ty, aliases, &params, bind);
                            (format!("{}: {hole}", f.name.name), arg)
                        })
                        .unzip();
                    format!(
                        "format(\"{vn} {{{{ {} }}}}\", {})",
                        parts.join(", "),
                        args.join(", ")
                    )
                }
            };
            out.push_str(&format!("            {pat} => {arm},\n"));
        }
        out.push_str("        }\n    }\n");
    }
    if want_default {
        // Rust requires `#[default]` on exactly one (unit) variant.
        let default_variant = decl.variants.iter().find(|v| {
            v.attrs
                .outer
                .iter()
                .any(|a| a.path.segments.len() == 1 && a.path.segments[0].name.name == "default")
        });
        if let Some(v) = default_variant {
            if matches!(v.body, StructBody::Unit) {
                out.push_str(&format!(
                    "    fn default() -> {name} {{ {name}::{} }}\n",
                    v.name.name
                ));
            }
        }
    }
    emit_order_methods(out, name, derives);
    out.push_str("}\n\n");
}

fn emit_named_struct_fmt_impl(
    out: &mut String,
    name: &str,
    method: &str,
    field_names: &[&str],
    fields: &[gossamer_ast::StructField],
    aliases: &HashMap<String, gossamer_ast::Type>,
    params: &HashSet<String>,
) {
    let mut tmpl = source_spelling(name).into_owned();
    // A struct with no fields reads as it is written, `Name {}`.
    if field_names.is_empty() {
        tmpl.push_str(" {{}}");
        out.push_str(&format!(
            "    fn {method}(&self) -> String {{ format(\"{tmpl}\") }}\n"
        ));
        return;
    }
    tmpl.push_str(" {{ ");
    for (i, f) in field_names.iter().enumerate() {
        if i > 0 {
            tmpl.push_str(", ");
        }
        tmpl.push_str(f);
        tmpl.push_str(": ");
        tmpl.push_str(fields.get(i).map_or("{:?}", |field| {
            field_render(method, &field.ty, aliases, params, "").0
        }));
    }
    tmpl.push_str(" }}");
    // A `String` field's `{:?}` placeholder quotes it, and a JSON field reads
    // as its JSON text, a string in quotes, as it does nested anywhere else.
    // Encoding a `json::Value` cannot fail, so its text is always the `Ok`.
    let argvals: Vec<String> = fields
        .iter()
        .map(|f| match json_module_spelling(&f.ty) {
            Some(module) => format!("{module}::encode(self.{}).unwrap_or(\"\")", f.name.name),
            None => field_render(method, &f.ty, aliases, params, &format!("self.{}", f.name.name)).1,
        })
        .collect();
    out.push_str(&format!(
        "    fn {method}(&self) -> String {{ format(\"{tmpl}\", {}) }}\n",
        argvals.join(", ")
    ));
}

/// `("<T, U>", "Name<T, U>")` for a generic struct, or `("", "Name")` for a
/// non-generic one. Lifetime / const params are skipped (rare in derives).
/// `(<T, U>, Name<T, U>)` for a generic enum, or `("", Name)` when it has no
/// parameters - the declaration and self-type spellings a derived `impl`
/// needs.
fn enum_generics(decl: &EnumDecl, qualified: &str) -> (String, String) {
    let names: Vec<&str> = decl
        .generics
        .params
        .iter()
        .filter_map(|p| match p {
            gossamer_ast::GenericParam::Type { name, .. } => Some(name.name.as_str()),
            _ => None,
        })
        .collect();
    if names.is_empty() {
        (String::new(), qualified.to_string())
    } else {
        let args = format!("<{}>", names.join(", "));
        (args.clone(), format!("{qualified}{args}"))
    }
}

fn struct_generics(decl: &StructDecl, qualified: &str) -> (String, String) {
    let names: Vec<&str> = decl
        .generics
        .params
        .iter()
        .filter_map(|p| match p {
            gossamer_ast::GenericParam::Type { name, .. } => Some(name.name.as_str()),
            _ => None,
        })
        .collect();
    if names.is_empty() {
        (String::new(), qualified.to_string())
    } else {
        let args = format!("<{}>", names.join(", "));
        (args.clone(), format!("{qualified}{args}"))
    }
}

/// Emits `Clone` / `PartialEq` / `Default` / `Debug` impls for a tuple
/// struct, using positional access `self.N` and positional construction
/// `Name(..)` (rewritten to the struct-literal form by
/// `rewrite_tuple_struct_ctors`). Debug renders `Name(v0, v1)`.
#[allow(
    clippy::too_many_lines,
    reason = "one block per derived trait; splitting scatters the emit"
)]
fn emit_tuple_struct_derive_impl(
    out: &mut String,
    decl: &StructDecl,
    ty: &TyId,
    fields: &[gossamer_ast::TupleField],
    derives: &[String],
    (structs, with_default): (&StructIdentities, &HashSet<String>),
    aliases: &HashMap<String, gossamer_ast::Type>,
) {
    let name = ty.path.as_str();
    // `{:?}` renders the type the user declared, not the path used to
    // reach it from the unit root.
    let bare = decl.name.name.as_str();
    let has = |t: &str| derives.iter().any(|d| d == t);
    let want_clone = has("Clone");
    let want_eq = has("PartialEq") || has("Eq");
    let want_cmp = has("PartialOrd") || has("Ord");
    let want_default = has("Default");
    let render_methods = rendering_method_names(derives);
    let want_rendering = !render_methods.is_empty();
    let want_order = ORDER_METHODS.iter().any(|(_, marker)| has(marker));
    if !(want_clone || want_eq || want_cmp || want_default || want_rendering || want_order) {
        return;
    }
    let (gen_decl, self_ty) = struct_generics(decl, name);
    let n = fields.len();
    out.push_str(&format!(
        "// Auto-derived from #[derive(...)] for {name}.\n#[gos_synthesized]\nimpl{gen_decl} {self_ty} {{\n"
    ));
    if want_clone {
        let init: Vec<String> = (0..n).map(|i| format!("self.{i}")).collect();
        out.push_str(&format!(
            "    fn clone(&self) -> {self_ty} {{ {bare}({}) }}\n",
            init.join(", ")
        ));
    }
    if want_eq {
        if n == 0 {
            out.push_str(&format!(
                "    fn eq(&self, other: &{self_ty}) -> bool {{ true }}\n"
            ));
        } else {
            let conds: Vec<String> = (0..n).map(|i| format!("self.{i} == other.{i}")).collect();
            out.push_str(&format!(
                "    fn eq(&self, other: &{self_ty}) -> bool {{ {} }}\n",
                conds.join(" && ")
            ));
        }
    }
    if want_cmp {
        out.push_str(&format!("    fn cmp(&self, other: &{self_ty}) -> i64 {{\n"));
        for (i, field) in fields.iter().enumerate() {
            out.push_str(&derived_cmp_field(
                &field.ty,
                &format!("self.{i}"),
                &format!("other.{i}"),
            ));
        }
        out.push_str("        0\n    }\n");
    }
    if want_default {
        let init: Option<Vec<String>> = fields
            .iter()
            .map(|f| field_default_literal(&f.ty, &ty.module, structs, aliases, with_default))
            .collect();
        if let Some(init) = init {
            out.push_str(&format!(
                "    fn default() -> {self_ty} {{ {bare}({}) }}\n",
                init.join(", ")
            ));
        }
    }
    let params = param_name_set(&decl.generics);
    for render_method in &render_methods {
        let (placeholders, argvals): (Vec<&str>, Vec<String>) = fields
            .iter()
            .enumerate()
            .map(|(i, f)| {
                field_render(render_method, &f.ty, aliases, &params, &format!("self.{i}"))
            })
            .unzip();
        out.push_str(&format!(
            "    fn {render_method}(&self) -> String {{ format(\"{}({})\", {}) }}\n",
            source_spelling(bare),
            placeholders.join(", "),
            argvals.join(", ")
        ));
    }
    emit_order_methods(out, &self_ty, derives);
    out.push_str("}\n");
}

fn emit_struct_derive_impl(
    out: &mut String,
    decl: &StructDecl,
    ty: &TyId,
    fields: &[gossamer_ast::StructField],
    derives: &[String],
    (structs, with_default): (&StructIdentities, &HashSet<String>),
    aliases: &HashMap<String, gossamer_ast::Type>,
) {
    let name = ty.path.as_str();
    let has = |t: &str| derives.iter().any(|d| d == t);
    let want_clone = has("Clone");
    let want_eq = has("PartialEq") || has("Eq");
    let want_cmp = has("PartialOrd") || has("Ord");
    let want_default = has("Default");
    let render_methods = rendering_method_names(derives);
    let want_rendering = !render_methods.is_empty();
    let want_order = ORDER_METHODS.iter().any(|(_, marker)| has(marker));
    if !(want_clone || want_eq || want_cmp || want_default || want_rendering || want_order) {
        return;
    }
    // `(gen_decl, self_ty)` = ("<T>", "Pair<T>") for a generic struct, else
    // ("", "Pair"). Named structs reconstruct with braced literals.
    let (gen_decl, self_ty) = struct_generics(decl, name);
    let field_names: Vec<&str> = fields.iter().map(|f| f.name.name.as_str()).collect();
    out.push_str(&format!(
        "// Auto-derived from #[derive(...)] for {name}.\n#[gos_synthesized]\nimpl{gen_decl} {self_ty} {{\n"
    ));
    if want_clone {
        // Reconstruct with a field-by-field copy. In the GC model a value
        // struct's fields are shared by copy; this avoids a per-field
        // `.clone()` call (which the VM's name-global method dispatch would
        // misroute back to `Type::clone`).
        let init = field_names
            .iter()
            .map(|field| (*field, format!("self.{field}")))
            .collect::<Vec<_>>();
        let init_refs = init
            .iter()
            .map(|(field, value)| (*field, value.as_str()))
            .collect::<Vec<_>>();
        out.push_str(&format!(
            "    fn clone(&self) -> {self_ty} {{ {} }}\n",
            named_struct_literal(name, &init_refs)
        ));
    }
    if want_eq {
        if field_names.is_empty() {
            out.push_str(&format!(
                "    fn eq(&self, other: &{self_ty}) -> bool {{ true }}\n"
            ));
        } else {
            let conds: Vec<String> = field_names
                .iter()
                .map(|f| format!("self.{f} == other.{f}"))
                .collect();
            out.push_str(&format!(
                "    fn eq(&self, other: &{self_ty}) -> bool {{ {} }}\n",
                conds.join(" && ")
            ));
        }
    }
    if want_cmp {
        // Lexicographic field-by-field ordering returning -1 / 0 / 1; the
        // operator routing tests `Type::cmp(a, b) <op> 0`. Each `<` recurses:
        // scalars / String compare natively, a nested struct routes to its own
        // `cmp`.
        out.push_str(&format!("    fn cmp(&self, other: &{self_ty}) -> i64 {{\n"));
        for (f, field) in field_names.iter().zip(fields.iter()) {
            out.push_str(&derived_cmp_field(
                &field.ty,
                &format!("self.{f}"),
                &format!("other.{f}"),
            ));
        }
        out.push_str("        0\n    }\n");
    }
    if want_default {
        // Every field needs a zero value; a field without one leaves Default
        // unsynthesized, and `derive_default_diags` reports it. A field with a
        // declared default is left out, so the literal builds it from that.
        let init: Option<Vec<(String, String)>> = fields
            .iter()
            .filter(|f| f.default.is_none())
            .map(|f| {
                field_default_literal(&f.ty, &ty.module, structs, aliases, with_default)
                    .map(|v| (f.name.name.clone(), v))
            })
            .collect();
        if let Some(init) = init {
            let init_refs = init
                .iter()
                .map(|(field, value)| (field.as_str(), value.as_str()))
                .collect::<Vec<_>>();
            out.push_str(&format!(
                "    fn default() -> {self_ty} {{ {} }}\n",
                named_struct_literal(name, &init_refs)
            ));
        }
    }
    for render_method in &render_methods {
        emit_named_struct_fmt_impl(
            out,
            &public_stdlib_type_spelling(&decl.name.name).unwrap_or_else(|| decl.name.name.clone()),
            render_method,
            &field_names,
            fields,
            aliases,
            &param_name_set(&decl.generics),
        );
    }
    emit_order_methods(out, &self_ty, derives);
    out.push_str("}\n\n");
}

/// Reports every serde attribute that is malformed, names nothing, or sits
/// where it has no effect, and every struct or enum whose fields or variants
/// share a written name.
fn serde_attribute_diags(sf: &SourceFile) -> Vec<crate::ParseDiagnostic> {
    let mut checker = SerdeAttrChecker {
        struct_names: struct_identities(sf),
        aliases: alias_targets(&sf.items),
        enum_units: enum_unit_variants(&sf.items),
        diags: Vec::new(),
    };
    for (module, item) in flatten_active_items_with_modules(&sf.items) {
        match &item.kind {
            ItemKind::Struct(decl) => checker.check_struct(&module, item, decl),
            ItemKind::Enum(decl) => checker.check_enum(&module, item, decl),
            _ => {}
        }
    }
    checker.diags
}

/// What [`serde_attribute_diags`] reads the program through, and what it has
/// reported so far.
struct SerdeAttrChecker {
    struct_names: StructIdentities,
    aliases: HashMap<String, gossamer_ast::Type>,
    enum_units: HashMap<String, Vec<String>>,
    diags: Vec<crate::ParseDiagnostic>,
}

impl SerdeAttrChecker {
    fn report(&mut self, target: String, problem: String, span: Span) {
        self.diags.push(crate::ParseDiagnostic::new(
            crate::ParseError::SerdeAttribute { target, problem },
            span,
        ));
    }

    fn describe(problem: gossamer_ast::serde_attrs::SerdeAttrProblem) -> String {
        use gossamer_ast::serde_attrs::SerdeAttrProblem;
        match problem {
            SerdeAttrProblem::NeedsString(name) => {
                format!("`#[{name}]` takes one quoted string: `#[{name}(\"...\")]`")
            }
            SerdeAttrProblem::UnknownRule(rule) => format!(
                "`#[rename_all(\"{rule}\")]` names no rule; use one of {}",
                gossamer_ast::serde_attrs::RenameRule::ALL
                    .iter()
                    .map(|(name, _)| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            SerdeAttrProblem::BadDefault(text) => {
                format!("`#[default({text})]` is not a literal, `None`, or a unit variant")
            }
        }
    }

    /// The names of the attributes among `names` that `attrs` carries.
    fn present(attrs: &gossamer_ast::Attrs, names: &[&str]) -> Vec<String> {
        attrs
            .outer
            .iter()
            .filter_map(|a| a.path.segments.last().map(|s| s.name.name.clone()))
            .filter(|n| names.contains(&n.as_str()))
            .collect()
    }

    /// Whether `value` fits a field of kind `kind`.
    fn fits(&self, value: &gossamer_ast::serde_attrs::DefaultValue, kind: &FieldKind) -> bool {
        use gossamer_ast::serde_attrs::DefaultValue;
        let kind = match (value, kind) {
            (DefaultValue::None, FieldKind::Option(_)) => return true,
            (_, FieldKind::Option(inner)) => inner.as_ref(),
            (_, kind) => kind,
        };
        match (value, kind) {
            (DefaultValue::Int(_), FieldKind::I64 | FieldKind::Int(_) | FieldKind::U64(_))
            | (DefaultValue::Int(_) | DefaultValue::Float(_), FieldKind::Float(_))
            | (DefaultValue::Bool(_), FieldKind::Bool)
            | (DefaultValue::Str(_), FieldKind::String)
            | (DefaultValue::Char(_), FieldKind::Char) => true,
            (DefaultValue::Variant(name), FieldKind::Enum(ty)) => self
                .enum_units
                .get(ty.symbol.as_str())
                .is_some_and(|units| units.iter().any(|u| u == name)),
            _ => false,
        }
    }

    /// Checks a struct's or enum's own attributes, answering its options.
    fn check_container(
        &mut self,
        name: &str,
        item: &Item,
    ) -> gossamer_ast::serde_attrs::SerdeContainer {
        let (container, problems) =
            gossamer_ast::serde_attrs::SerdeContainer::read(&item.attrs);
        for problem in problems {
            self.report(format!("`{name}`"), Self::describe(problem), item.span);
        }
        for attr in Self::present(&item.attrs, &["rename", "skip"]) {
            self.report(
                format!("`{name}`"),
                format!("`#[{attr}]` has no effect on a type; it belongs on a field or variant"),
                item.span,
            );
        }
        container
    }

    /// Checks named fields' attributes, answering the keys they are written
    /// under.
    fn check_fields(
        &mut self,
        module: &str,
        fields: &[gossamer_ast::StructField],
        owner: &str,
        rule: Option<gossamer_ast::serde_attrs::RenameRule>,
    ) -> Vec<String> {
        let mut keys = Vec::new();
        for field in fields {
            let target = format!("field `{}` of {owner}", field.name.name);
            let (options, problems) = SerdeField::read(&field.attrs);
            for problem in problems {
                self.report(target.clone(), Self::describe(problem), field.ty.span);
            }
            for attr in Self::present(&field.attrs, &["tag", "rename_all"]) {
                self.report(
                    target.clone(),
                    format!("`#[{attr}]` has no effect on a field; it belongs on the type"),
                    field.ty.span,
                );
            }
            if let Some(FieldDefault::Value(value)) = &options.default
                && let Some(kind) =
                    FieldKind::from_type(&field.ty, module, &self.struct_names, &self.aliases)
                && !self.fits(value, &kind)
            {
                self.report(
                    target.clone(),
                    format!(
                        "`#[default(..)]` names a value that does not fit `{}`",
                        ty_to_string(&field.ty)
                    ),
                    field.ty.span,
                );
            }
            if !options.skip {
                keys.push(options.key(&field.name.name, rule));
            }
        }
        keys
    }

    fn check_struct(&mut self, module: &str, item: &Item, decl: &gossamer_ast::StructDecl) {
        let name = decl.name.name.clone();
        let container = self.check_container(&name, item);
        if container.tag.is_some() {
            self.report(
                format!("`{name}`"),
                "`#[tag]` has no effect on a struct; it belongs on an enum".to_string(),
                item.span,
            );
        }
        match &decl.body {
            StructBody::Named(fields) => {
                let keys =
                    self.check_fields(module, fields, &format!("`{name}`"), container.rename_all);
                if let Some(key) = first_repeat(&keys) {
                    self.report(
                        format!("`{name}`"),
                        format!("two fields are written under the key `{key}`"),
                        item.span,
                    );
                }
            }
            StructBody::Tuple(fields) => {
                for (i, field) in fields.iter().enumerate() {
                    let placed = ["rename", "skip", "default", "tag", "rename_all"];
                    for attr in Self::present(&field.attrs, &placed) {
                        self.report(
                            format!("field `{i}` of `{name}`"),
                            format!("`#[{attr}]` has no effect on a positional field"),
                            field.ty.span,
                        );
                    }
                }
            }
            StructBody::Unit => {}
        }
    }

    fn check_enum(&mut self, module: &str, item: &Item, decl: &gossamer_ast::EnumDecl) {
        use gossamer_ast::serde_attrs::SerdeAttrProblem;
        let name = decl.name.name.clone();
        let container = self.check_container(&name, item);
        let mut names = Vec::new();
        for variant in &decl.variants {
            let target = format!("variant `{}` of `{name}`", variant.name.name);
            let (options, problems) = SerdeField::read(&variant.attrs);
            // `#[default]` on a variant marks `#[derive(Default)]`'s choice.
            for problem in problems {
                if !matches!(problem, SerdeAttrProblem::BadDefault(_)) {
                    self.report(target.clone(), Self::describe(problem), item.span);
                }
            }
            for attr in Self::present(&variant.attrs, &["skip", "tag", "rename_all"]) {
                self.report(
                    target.clone(),
                    format!("`#[{attr}]` has no effect on a variant"),
                    item.span,
                );
            }
            names.push(options.key(&variant.name.name, container.rename_all));
            match &variant.body {
                StructBody::Named(fields) => {
                    let keys = self.check_fields(module, fields, &target, None);
                    if let Some(tag) = &container.tag
                        && keys.iter().any(|k| k == tag)
                    {
                        self.report(
                            target.clone(),
                            format!("a field is written under the tag member `{tag}`"),
                            item.span,
                        );
                    }
                }
                StructBody::Tuple(fields) if container.tag.is_some() => {
                    let holds_struct = matches!(
                        fields.as_slice(),
                        [only] if matches!(
                            FieldKind::from_type(&only.ty, module, &self.struct_names, &self.aliases),
                            Some(FieldKind::Struct(_))
                        )
                    );
                    if !holds_struct {
                        self.report(
                            target.clone(),
                            "a variant of a `#[tag]` enum is a unit variant, a struct \
                             variant, or one field holding a struct"
                                .to_string(),
                            item.span,
                        );
                    }
                }
                _ => {}
            }
        }
        if let Some(repeat) = first_repeat(&names) {
            self.report(
                format!("`{name}`"),
                format!("two variants are written under the name `{repeat}`"),
                item.span,
            );
        }
    }
}

/// The first name `names` holds twice.
fn first_repeat(names: &[String]) -> Option<&str> {
    let mut seen = HashSet::new();
    names.iter().find(|n| !seen.insert(n.as_str())).map(String::as_str)
}

/// The unit variant names of every enum, by the symbol its serde codecs use.
fn enum_unit_variants(items: &[Item]) -> HashMap<String, Vec<String>> {
    flatten_active_items_with_modules(items)
        .into_iter()
        .filter_map(|(module, item)| match &item.kind {
            ItemKind::Enum(decl) => Some((
                TyId::new(&module, &decl.name.name).symbol,
                decl.variants
                    .iter()
                    .filter(|v| matches!(v.body, StructBody::Unit))
                    .map(|v| v.name.name.clone())
                    .collect(),
            )),
            _ => None,
        })
        .collect()
}
