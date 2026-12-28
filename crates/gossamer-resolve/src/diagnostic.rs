//! Diagnostics emitted by the name resolver.

#![forbid(unsafe_code)]

use std::fmt;

use gossamer_lex::Span;
use thiserror::Error;

/// Prefix of the per-type serde functions the autoderive stage synthesizes.
/// A call to one that does not exist means that stage declined the type and
/// reported why, so the missing name is not the user's to act on.
const SYNTHESIZED_SERDE_PREFIX: &str = "__gos_serde_";

/// Note and help for a call that leaves a parameter unfilled: which
/// parameters must be given, and which may be left out.
fn missing_argument_help(
    out: gossamer_diagnostics::Diagnostic,
    missing: &str,
    plural: bool,
    optional: &str,
) -> gossamer_diagnostics::Diagnostic {
    let subject = if plural {
        format!("{missing} have no defaults")
    } else {
        format!("{missing} has no default")
    };
    let out = out.with_note(format!(
        "{subject}, so every call supplies a value - positionally or by name"
    ));
    if optional.is_empty() {
        out
    } else {
        out.with_help(format!("only {optional} may be omitted"))
    }
}

/// Note and help for a std macro named as a value path: what a macro is,
/// and the spelling that works.
fn std_macro_help(
    out: gossamer_diagnostics::Diagnostic,
    name: &str,
) -> gossamer_diagnostics::Diagnostic {
    out.with_note(
        "the set is fixed and expands where it is written, so it has no \
         function to call or pass as a value"
            .to_string(),
    )
    .with_help(format!(
        "write `{name}(..)`; it is in scope without an import"
    ))
}

/// Suggestion or help for a `use` path that names no module: the closest
/// real module path when one is near, otherwise how a path is spelled.
/// Built-in type names no module exports and no `use` reaches: the
/// language declares them, so writing an import for one names a module
/// that was never going to exist.
const BUILTIN_TYPE_NAMES: &[&str] = &[
    "String", "Tuple", "bool", "char", "i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64",
    "isize", "usize", "f32", "f64",
];

/// Edit distance within which another name counts as a misspelling of
/// `name`. Two edits on a name of three characters or fewer reach names that
/// share one letter with it.
pub(crate) fn spelling_budget(name: &str) -> usize {
    if name.chars().count() <= 3 { 1 } else { 2 }
}

/// Attaches `path` as the corrected spelling of the path at `location`.
///
/// `use_decl` says what the location covers (see
/// [`ResolveDiagnostic::use_decl`]): replacing a declaration that carries
/// more than its path would drop the rest of it, so there the path is named
/// and the edit is left to the writer.
fn with_path_correction(
    out: gossamer_diagnostics::Diagnostic,
    location: gossamer_diagnostics::Location,
    use_decl: Option<bool>,
    path: &str,
) -> gossamer_diagnostics::Diagnostic {
    let message = format!("did you mean `{path}`?");
    match use_decl {
        None => out.with_suggestion(gossamer_diagnostics::Suggestion::replacement(
            location,
            message,
            path.to_string(),
        )),
        Some(true) => out.with_suggestion(gossamer_diagnostics::Suggestion::replacement(
            location,
            message,
            format!("use {path}"),
        )),
        Some(false) => out.with_help(message),
    }
}

fn unknown_module_help(
    out: gossamer_diagnostics::Diagnostic,
    location: gossamer_diagnostics::Location,
    path: &str,
    candidate: Option<&str>,
    use_decl: Option<bool>,
) -> gossamer_diagnostics::Diagnostic {
    if BUILTIN_TYPE_NAMES.contains(&path) {
        return out.with_help(format!(
            "`{path}` is a built-in type, in scope everywhere; drop the `use`"
        ));
    }
    // A path rooted at the unit itself names one of its own modules, so
    // neither the standard library nor a spelling drawn from it is what the
    // reader needs.
    if is_relative_path(path) {
        return match candidate {
            Some(known) => with_path_correction(out, location, use_decl, known),
            None => out.with_help(
                "a `crate::` / `super::` / `self::` path names a module of this package \
                 or an item one declares; a file is a module, so add the file that \
                 declares it, or correct the path"
                    .to_string(),
            ),
        };
    }
    match closest_module_path(path) {
        Some(known) => with_path_correction(out, location, use_decl, &format!("std::{known}")),
        None => out.with_help(
            "a standard library path is spelled in full, as in \
             `use std::encoding::json`; `gos doc std` lists the modules"
                .to_string(),
        ),
    }
}

/// A single resolver diagnostic with its source span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveDiagnostic {
    /// The specific error that occurred.
    pub error: ResolveError,
    /// Where in the source the error was detected.
    pub span: Span,
    /// Closest name visible where the error was raised.
    ///
    /// Locals, parameters, and closure bindings exist only in the resolver's
    /// scope stack, so the candidate is captured at the point of failure;
    /// nothing downstream can reconstruct that scope.
    pub in_scope_candidate: Option<String>,
    /// Set when `span` covers a whole `use` declaration instead of a path:
    /// `true` for the plain `use PATH` form, `false` for one that carries
    /// more (an alias, a brace list, a group, a `cfg`, a glob). A corrected
    /// path replaces a plain declaration whole and is only named otherwise.
    pub use_decl: Option<bool>,
}

impl ResolveDiagnostic {
    /// Constructs a diagnostic pairing an error with its source span.
    #[must_use]
    pub const fn new(error: ResolveError, span: Span) -> Self {
        Self {
            error,
            span,
            in_scope_candidate: None,
            use_decl: None,
        }
    }

    /// Attaches the closest name that was visible where the error was raised.
    #[must_use]
    pub fn with_candidate(mut self, candidate: Option<String>) -> Self {
        self.in_scope_candidate = candidate;
        self
    }

    /// Records that the span is a whole `use` declaration, and whether it is
    /// the plain `use PATH` form.
    #[must_use]
    pub const fn with_use_decl(mut self, use_decl: Option<bool>) -> Self {
        self.use_decl = use_decl;
        self
    }
}

impl fmt::Display for ResolveDiagnostic {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}", self.error)
    }
}

/// Every failure mode the resolver can report.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ResolveError {
    /// The first segment of a path could not be resolved to any name in
    /// the current scope.
    #[error("cannot find `{name}` in this scope")]
    UnresolvedName {
        /// Name that could not be resolved.
        name: String,
    },
    /// A name read inside the initializer of the `let` that declares it.
    #[error("cannot find `{name}` in this scope")]
    UsedInOwnInitializer {
        /// The name the enclosing `let` declares.
        name: String,
    },
    /// A resolved name exists, but in the wrong namespace for this usage.
    #[error("expected {expected} but `{name}` is a {found}")]
    WrongNamespace {
        /// Name that was looked up.
        name: String,
        /// Namespace the caller was searching.
        expected: &'static str,
        /// Namespace where the name actually lives.
        found: &'static str,
    },
    /// A `use` path that names no stdlib module or registered external item.
    #[error("module `{path}` does not exist")]
    UnknownModulePath {
        /// The path as written.
        path: String,
    },
    /// Two items in the same module share a name.
    #[error("the name `{name}` is defined multiple times in this module")]
    DuplicateItem {
        /// Conflicting name.
        name: String,
    },
    /// Two `use` declarations import the same final name.
    #[error("the name `{name}` is imported multiple times in this scope")]
    DuplicateImport {
        /// Conflicting name.
        name: String,
    },
    /// A `use` path whose module exists but which names an item that
    /// module does not export.
    #[error("no `{name}` in `std::{module}`")]
    UnknownStdItem {
        /// Item name as written.
        name: String,
        /// `std::`-relative path of the module that was searched.
        module: String,
    },
    /// A `use` path naming a spelling that a canonical type replaced.
    #[error("`{path}` does not exist - use `{replacement}` instead")]
    RemovedStdItem {
        /// The path as written.
        path: String,
        /// The canonical name to import instead.
        replacement: String,
    },
    /// A compiler-known call named as a value path (`fmt::println(..)`).
    /// It expands at parse time and the runtime binds no callable for
    /// it, so the path has nothing to call.
    #[error("`{path}` is a compiler-known call; it is written `{name}(..)`")]
    StdMacroAsValue {
        /// The path as written, `std::`-relative.
        path: String,
        /// The macro's own name, for the `name!(..)` spelling.
        name: String,
    },
    /// An item declared without `pub` named from outside the module
    /// that declares it.
    #[error("{kind} `{name}` is private to module `{module}`")]
    PrivateItem {
        /// Item name as declared.
        name: String,
        /// `::`-joined path of the module the item is private to.
        module: String,
        /// Item shape, for the message.
        kind: &'static str,
    },
    /// A std free function called with its data argument in the slot it
    /// occupied before every module took its data first.
    #[error("`{callee}` takes its data first")]
    DataLastCallOrder {
        /// The call as written, module-qualified.
        callee: String,
        /// The parameter list in the order the function declares it.
        params: String,
    },
    /// A declaration under one of the compiler-known call names. The
    /// parser expands `println(..)` where it is written, so a `fn` or a
    /// binding under that name could never be reached.
    #[error("`{name}` is a compiler-known call and cannot be declared")]
    ReservedCallName {
        /// The name as written.
        name: String,
        /// What was being declared, for the message.
        kind: &'static str,
    },
    /// An or-pattern whose alternatives bind different names: the arm reads
    /// a name one alternative leaves unbound.
    #[error("`{name}` is bound in one alternative of this pattern but not in another")]
    OrPatternBindings {
        /// A name some alternative does not bind.
        name: String,
    },
    /// A field default that reads `self` or another field of its struct. A
    /// default is evaluated before the value it fills exists.
    #[error("the default of field `{field}` reads `{name}`")]
    FieldDefaultReadsValue {
        /// The field whose default reads the name.
        field: String,
        /// The name it reads: `self` or another field.
        name: String,
    },
    /// A `use path::*` whose path names no enum. A glob imports an enum's
    /// variants; a module's items are imported by name.
    #[error("`use {path}::*` names no enum")]
    GlobOfNonEnum {
        /// The path before `::*`, as written.
        path: String,
    },
    /// A `match` arm whose single name resolves to nothing but misspells a
    /// variant. As a binding it would match every value.
    #[error("`{name}` is not a variant in scope; did you mean `{variant}`?")]
    UppercaseBindingPattern {
        /// The name as written.
        name: String,
        /// The variant the name most likely misspells.
        variant: String,
    },
    /// A call to a function specialised per type (one that reflects its type
    /// parameter with `typeInfo::<T>()` or codes it through typed serde)
    /// written without the turbofish that names the type, so no
    /// specialisation of it exists.
    #[error(
        "`{name}` is specialised for each type it is called with, so a call to it names the type"
    )]
    ReflectingCallWithoutType {
        /// The function as written.
        name: String,
    },
    /// A `typeInfo::<T>()` naming a type this unit does not declare, or
    /// one whose shape carries nothing to reflect.
    #[error("`typeInfo::<{name}>()` has nothing to reflect")]
    UnreflectableType {
        /// Type as the user spelled it in the turbofish.
        name: String,
    },
    /// A `break` or `continue` written where no loop encloses it.
    #[error("`{keyword}` outside of a loop")]
    LoopControlOutsideLoop {
        /// The keyword as written, `break` or `continue`.
        keyword: String,
    },
    /// A `break 'label` / `continue 'label` naming no enclosing loop.
    #[error("no enclosing loop is labelled `\'{label}`")]
    UnknownLoopLabel {
        /// The keyword as written, `break` or `continue`.
        keyword: String,
        /// Label as written, without its leading apostrophe.
        label: String,
        /// Labels that are in scope here, for the help line.
        in_scope: Vec<String>,
    },
    /// A `name:` argument label naming no parameter of the callee.
    #[error("`{name}` is not a parameter of this function")]
    UnknownNamedArgument {
        /// Label as the caller wrote it.
        name: String,
        /// Declared parameter names, for the help line.
        expected: String,
    },
    /// The same parameter named twice in one call.
    #[error("`{name}` is given twice in this call")]
    DuplicateNamedArgument {
        /// Label as the caller wrote it.
        name: String,
    },
    /// A positional argument written after a labelled one.
    #[error("positional arguments must come before named ones")]
    PositionalAfterNamed,
    /// A labelled call to a method more than one type declares
    /// differently.
    #[error("`{method}` is declared with different parameters by more than one type")]
    AmbiguousNamedArgument {
        /// Method name as written.
        method: String,
        /// One declaring type.
        first: String,
        /// Another declaring type, whose parameters differ.
        second: String,
    },
    /// A `name:` label on a call this pass cannot match to a declaration.
    #[error("`{name}:` cannot be matched to a parameter of {target}")]
    NamedArgumentTarget {
        /// Label as the caller wrote it.
        name: String,
        /// Description of the call target.
        target: String,
    },
    /// A call that leaves a parameter with neither an argument nor a
    /// default. Reported here rather than as an arity mismatch because
    /// names and defaults make the count a poor description of the
    /// problem: a call can supply the declared number of arguments and
    /// still leave a parameter unfilled.
    #[error("this call gives no value for {missing}")]
    MissingRequiredArgument {
        /// Backticked, comma-joined names of the unfilled parameters.
        missing: String,
        /// Whether more than one parameter is unfilled.
        plural: bool,
        /// Backticked, comma-joined parameters that do have defaults.
        optional: String,
    },
    /// A parameter default that is not a value known while compiling.
    #[error("a parameter default must be a value known while compiling")]
    NonConstantDefault {
        /// Parameter the default was written on.
        name: String,
    },
    /// A bare enum-variant name that more than one enum declares.
    #[error("`{name}` is a variant of more than one enum")]
    AmbiguousVariant {
        /// Variant name as written.
        name: String,
        /// Enums that declare a variant of this name, in source order.
        enums: Vec<String>,
    },
    /// A bare name that resolves nowhere in scope but names an item some
    /// module in this unit declares.
    #[error("`{name}` is not in scope; module `{module}` declares it")]
    NotImported {
        /// Name as written.
        name: String,
        /// `::`-joined path of the module that declares it.
        module: String,
    },
    /// A path headed by a dependency package's module that the file
    /// never imported.
    #[error("`{module}` is a dependency of this project and is not imported here")]
    DependencyNotImported {
        /// Module name as written at the head of the path.
        module: String,
        /// Project id the dependency is published under.
        id: String,
    },
    /// Two dependency packages whose names normalize to one module name.
    /// A `-` is not part of an identifier, so a package name carrying one is
    /// reached through the same name with `_` in its place - which two
    /// packages can share.
    #[error("dependencies `{first}` and `{second}` are both reached as `{module}`")]
    DependencyModuleCollision {
        /// Module name both packages normalize to.
        module: String,
        /// Project id of the package that claimed the name.
        first: String,
        /// Project id of the package that collides with it.
        second: String,
    },
    /// A dependency reached under a name this package's own root already
    /// gives a module or an item.
    #[error(
        "the dependency `{dependency}` is reached as `{module}`, a name this package already uses"
    )]
    DependencyNameTaken {
        /// The name both claim.
        module: String,
        /// Project id of the dependency.
        dependency: String,
    },
    /// A `mod name;` declaration with no source behind it.
    #[error("no source file for module `{name}`")]
    MissingModuleSource {
        /// Module name as declared.
        name: String,
    },
}

impl ResolveError {
    /// Returns a short stable tag useful for snapshot tests.
    #[must_use]
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::UnknownModulePath { .. } => "unknown-module-path",
            Self::UnresolvedName { .. } => "unresolved-name",
            Self::UsedInOwnInitializer { .. } => "used-in-own-initializer",
            Self::WrongNamespace { .. } => "wrong-namespace",
            Self::DuplicateItem { .. } => "duplicate-item",
            Self::DataLastCallOrder { .. } => "data-last-call-order",
            Self::DuplicateImport { .. } => "duplicate-import",
            Self::UnknownStdItem { .. } => "unknown-std-item",
            Self::RemovedStdItem { .. } => "removed-std-item",
            Self::StdMacroAsValue { .. } => "std-macro-as-value",
            Self::PrivateItem { .. } => "private-item",
            Self::UnreflectableType { .. } => "unreflectable-type",
            Self::UppercaseBindingPattern { .. } => "uppercase-binding-pattern",
            Self::GlobOfNonEnum { .. } => "glob-of-non-enum",
            Self::OrPatternBindings { .. } => "or-pattern-bindings",
            Self::FieldDefaultReadsValue { .. } => "field-default-reads-value",
            Self::ReflectingCallWithoutType { .. } => "reflecting-call-without-type",
            Self::ReservedCallName { .. } => "reserved-call-name",
            Self::UnknownNamedArgument { .. } => "unknown-named-argument",
            Self::DuplicateNamedArgument { .. } => "duplicate-named-argument",
            Self::PositionalAfterNamed => "positional-after-named",
            Self::AmbiguousNamedArgument { .. } => "ambiguous-named-argument",
            Self::NamedArgumentTarget { .. } => "named-argument-target",
            Self::NonConstantDefault { .. } => "non-constant-default",
            Self::MissingRequiredArgument { .. } => "missing-required-argument",
            Self::AmbiguousVariant { .. } => "ambiguous-variant",
            Self::NotImported { .. } => "not-imported",
            Self::DependencyNotImported { .. } => "dependency-not-imported",
            Self::DependencyModuleCollision { .. } => "dependency-module-collision",
            Self::DependencyNameTaken { .. } => "dependency-name-taken",
            Self::MissingModuleSource { .. } => "missing-module-source",
            Self::LoopControlOutsideLoop { .. } => "loop-control-outside-loop",
            Self::UnknownLoopLabel { .. } => "unknown-loop-label",
        }
    }

    /// Whether this error is about a name an earlier stage produced rather
    /// than one the user wrote: a parser recovery placeholder, or a
    /// synthesized function the autoderive stage declined to emit.
    ///
    /// In both cases that stage has already reported the actionable error,
    /// and repeating it here would point the user at a name absent from
    /// their source.
    #[must_use]
    pub fn is_about_parse_placeholder(&self) -> bool {
        if let Self::UnresolvedName { name } = self
            && name.starts_with(SYNTHESIZED_SERDE_PREFIX)
        {
            return true;
        }
        let reported = match self {
            Self::UnresolvedName { name }
            | Self::UsedInOwnInitializer { name }
            | Self::WrongNamespace { name, .. }
            | Self::DuplicateItem { name }
            | Self::AmbiguousVariant { name, .. }
            | Self::MissingModuleSource { name }
            | Self::UnreflectableType { name }
            | Self::UppercaseBindingPattern { name, .. }
            | Self::ReflectingCallWithoutType { name }
            | Self::ReservedCallName { name, .. }
            | Self::UnknownNamedArgument { name, .. }
            | Self::DuplicateNamedArgument { name }
            | Self::NamedArgumentTarget { name, .. }
            | Self::NonConstantDefault { name }
            | Self::DuplicateImport { name } => name,
            Self::PositionalAfterNamed
            | Self::MissingRequiredArgument { .. }
            | Self::LoopControlOutsideLoop { .. }
            | Self::DataLastCallOrder { .. }
            | Self::GlobOfNonEnum { .. }
            | Self::OrPatternBindings { .. }
            | Self::FieldDefaultReadsValue { .. }
            | Self::UnknownLoopLabel { .. } => return false,
            Self::DependencyNotImported { module, .. } => module,
            Self::DependencyModuleCollision { module, .. }
            | Self::DependencyNameTaken { module, .. } => module,
            Self::AmbiguousNamedArgument { method, .. } => method,
            Self::UnknownModulePath { path }
            | Self::RemovedStdItem { path, .. }
            | Self::StdMacroAsValue { path, .. } => path,
            Self::PrivateItem { name, module, .. } => {
                return name
                    .split("::")
                    .chain(module.split("::"))
                    .any(gossamer_ast::common::is_error_name);
            }
            Self::UnknownStdItem { name, module } | Self::NotImported { name, module } => {
                return name
                    .split("::")
                    .chain(module.split("::"))
                    .any(gossamer_ast::common::is_error_name);
            }
        };
        reported
            .split("::")
            .any(gossamer_ast::common::is_error_name)
    }

    /// Stable error code used by the diagnostics framework.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnresolvedName { .. } | Self::UsedInOwnInitializer { .. } => "GR0001",
            Self::WrongNamespace { .. } => "GR0002",
            Self::DuplicateItem { .. } => "GR0003",
            Self::DuplicateImport { .. } => "GR0004",
            Self::UnknownModulePath { .. } => "GR0005",
            Self::RemovedStdItem { .. } => "GR0006",
            Self::UnknownStdItem { .. } => "GR0007",
            Self::PrivateItem { .. } => "GR0008",
            Self::AmbiguousVariant { .. } => "GR0009",
            Self::MissingModuleSource { .. } => "GR0010",
            Self::NotImported { .. } => "GR0011",
            Self::UnreflectableType { .. } => "GR0012",
            Self::UnknownNamedArgument { .. }
            | Self::DuplicateNamedArgument { .. }
            | Self::PositionalAfterNamed
            | Self::AmbiguousNamedArgument { .. }
            | Self::NamedArgumentTarget { .. } => "GR0013",
            Self::NonConstantDefault { .. } => "GR0014",
            Self::MissingRequiredArgument { .. } => "GR0015",
            Self::DependencyNotImported { .. } => "GR0016",
            Self::LoopControlOutsideLoop { .. } | Self::UnknownLoopLabel { .. } => "GR0017",
            Self::StdMacroAsValue { .. } => "GR0018",
            Self::DependencyModuleCollision { .. } | Self::DependencyNameTaken { .. } => "GR0019",
            Self::ReservedCallName { .. } => "GR0020",
            Self::DataLastCallOrder { .. } => "GR0021",
            Self::UppercaseBindingPattern { .. } => "GR0022",
            Self::GlobOfNonEnum { .. } => "GR0024",
            Self::OrPatternBindings { .. } => "GR0025",
            Self::FieldDefaultReadsValue { .. } => "GR0026",
            Self::ReflectingCallWithoutType { .. } => "GR0023",
        }
    }
}

impl ResolveDiagnostic {
    /// Renders this diagnostic as a structured
    /// [`gossamer_diagnostics::Diagnostic`]. When `in_scope` is
    /// non-empty, an `UnresolvedName` diagnostic also carries a
    /// did-you-mean suggestion drawn from the provided names.
    #[must_use]
    pub fn to_diagnostic(&self, in_scope: &[&str]) -> gossamer_diagnostics::Diagnostic {
        use gossamer_diagnostics::{Code, Diagnostic, Location, Suggestion, suggest};
        let location = Location::new(self.span.file, self.span);
        let title = format!("{}", self.error);
        let mut out =
            Diagnostic::error(Code(self.error.code()), title.clone()).with_primary(location, title);
        if let ResolveError::UnresolvedName { name } = &self.error {
            // Names other languages give to constructs this one declines
            // (SPEC §17.5) point at what replaces them.
            let declined = match name.as_str() {
                "nil" | "null" | "undefined" => Some(
                    "there is no `nil`: absence is `Option<T>`, written `None` and matched as \
                     `Some(v)` / `None`",
                ),
                "recover" => Some(
                    "a panic is not recovered: return `Result<T, E>` for a failure the caller \
                     handles, and let a goroutine's panic end that goroutine",
                ),
                _ => None,
            };
            if let Some(help) = declined {
                return out.with_help(help);
            }
            if name == "std" {
                return out.with_help(
                    "a standard library item is named through its module: write \
                     `use std::<module>` with the file's imports, then `<module>::<item>`",
                );
            }
            if let Some(renamed) = crate::stdlib_exports::renamed_std_function(name) {
                return out.with_suggestion(Suggestion::replacement(
                    location,
                    format!("`{name}` is now `{renamed}`"),
                    renamed,
                ));
            }
            if let Some(replacement) = crate::stdlib_exports::canonical_collection_name(name) {
                return out.with_help(format!(
                    "`{replacement}` is the one spelling for this type; write `{replacement}` \
                     and import it with `use std::collections::{replacement}`"
                ));
            }
            let mut module_paths = crate::STDLIB_MODULE_PATHS.iter().filter(|path| {
                **path == name.as_str()
                    || path
                        .strip_suffix(name)
                        .is_some_and(|prefix| prefix.ends_with("::"))
            });
            if let (Some(path), None) = (module_paths.next(), module_paths.next()) {
                // The name is a real stdlib module, so the import is the fix.
                // A spelling candidate found below would be a different name
                // entirely, and applying it would rewrite a correct call onto
                // an unrelated type.
                return out.with_help(format!(
                    "standard library module `{name}` is not in scope; add `use std::{path}`"
                ));
            }
            if let Some(module) = crate::stdlib_exports::sole_stdlib_module_exporting(name) {
                // Exactly one standard library module exports this name, so
                // the import is unambiguous. A spelling candidate found below
                // would name a different item entirely.
                return out.with_help(format!(
                    "`{name}` is exported by `std::{module}`; add `use std::{module}::{name}`"
                ));
            }
            // The scope-derived candidate is checked first: it is the only
            // one that can name a local, a parameter, or a closure binding.
            let budget = spelling_budget(name);
            if let Some(suggestion) = self
                .in_scope_candidate
                .as_deref()
                .or_else(|| suggest(name, in_scope.iter().copied(), budget))
                .or_else(|| suggest(name, crate::scope::prelude_suggestion_names(), budget))
            {
                let message = format!("did you mean `{suggestion}`?");
                let written = (self.span.end - self.span.start) as usize;
                out = if written == name.len() {
                    out.with_suggestion(Suggestion::replacement(
                        location,
                        message,
                        suggestion.to_string(),
                    ))
                } else if !name.contains("::") && written > name.len() {
                    // A path that fails on its head is reported over the
                    // whole path; the candidate stands for the head alone,
                    // which is where the path starts.
                    let head = Span::new(
                        self.span.file,
                        self.span.start,
                        self.span.start + name.len() as u32,
                    );
                    out.with_suggestion(Suggestion::replacement(
                        Location::new(head.file, head),
                        message,
                        suggestion.to_string(),
                    ))
                } else {
                    out.with_help(message)
                };
            }
        } else {
            out = self.with_error_specific_help(out);
        }
        out
    }

    /// Attaches the help line for every resolve error that is not an
    /// unresolved name, which carries its own did-you-mean search.
    /// Help lines for the named-argument and parameter-default family.
    fn named_argument_help(
        &self,
        out: gossamer_diagnostics::Diagnostic,
    ) -> gossamer_diagnostics::Diagnostic {
        match &self.error {
            ResolveError::UnknownNamedArgument { expected, .. } => {
                if expected.is_empty() {
                    out.with_help("this function declares no parameters".to_string())
                } else {
                    out.with_help(format!("its parameters are `{expected}`"))
                }
            }
            ResolveError::DuplicateNamedArgument { .. } => {
                out.with_help("give each parameter at most once".to_string())
            }
            ResolveError::PositionalAfterNamed => out.with_help(
                "once a name is used, every later argument needs one too, because the \
                 positions after it are no longer in written order"
                    .to_string(),
            ),
            ResolveError::AmbiguousNamedArgument {
                method,
                first,
                second,
            } => out.with_help(format!(
                "`{first}` and `{second}` both declare `{method}`, with different parameters, \
                 and the receiver's type is not settled where the call is written; give the \
                 receiver a type annotation, or pass every argument by position"
            )),
            ResolveError::NamedArgumentTarget { .. } => out.with_help(
                "a name may only be given for a call to a function, method, or associated \
                 function declared in this package"
                    .to_string(),
            ),
            ResolveError::NonConstantDefault { .. } => out.with_help(
                "a default is spliced into every call that omits it, so it must be a \
                 value known while compiling: a literal (`10`, `-1`, `true`, `\"\"`), a \
                 `const` or associated const, integer arithmetic over those, a \
                 `comptime` expression, a variant (`Mode::Fast`, `None`), a function, or \
                 a construction, tuple, array, or collection literal built from those; \
                 a call to a function or a parameter's value is computed at run time"
                    .to_string(),
            ),
            _ => out,
        }
    }

    /// Help for the diagnostics about which package a path comes from: the
    /// import that names it, and the name two packages cannot share.
    fn with_dependency_help(
        &self,
        out: gossamer_diagnostics::Diagnostic,
    ) -> gossamer_diagnostics::Diagnostic {
        match &self.error {
            ResolveError::DependencyNotImported { module, id } => out.with_help(format!(
                "a dependency's items are reached through the import that names the \
                 package; add `use {module}` to this file, or \
                 `use \"{id}\" as {module}` to choose the name"
            )),
            ResolveError::DependencyModuleCollision {
                module,
                first,
                second,
            } => out
                .with_help(format!(
                    "name one of them in the manifest: \
                     `\"{second}\" = {{ .., module = \"..\" }}`, then reach it under \
                     that name (or through `use \"{second}\" as ..`)"
                ))
                .with_note(format!("`{first}` claimed `{module}` first"))
                .with_note(format!(
                    "a package name's `-` is not part of an identifier, so both reach \
                     source as `{module}`; the pairing is declared in `project.toml`, \
                     not in this file"
                )),
            ResolveError::DependencyNameTaken { module, dependency } => out.with_help(format!(
                "rename this package's `{module}` (a module is named by its file or \
                 folder), or reach the dependency under another name in the manifest: \
                 `\"{dependency}\" = {{ .., module = \"..\" }}`"
            )),
            _ => out,
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one arm per diagnostic that carries a help line"
    )]
    fn with_error_specific_help(
        &self,
        out: gossamer_diagnostics::Diagnostic,
    ) -> gossamer_diagnostics::Diagnostic {
        use gossamer_diagnostics::{Location, Suggestion, suggest};
        let location = Location::new(self.span.file, self.span);
        match &self.error {
            ResolveError::WrongNamespace {
                name,
                expected,
                found,
            } => out.with_help(format!(
                "use a {expected} in this position; `{name}` resolves to a {found}"
            )),
            error @ (ResolveError::LoopControlOutsideLoop { .. }
            | ResolveError::UnknownLoopLabel { .. }) => loop_control_help(out, location, error),
            ResolveError::StdMacroAsValue { name, .. } => std_macro_help(out, name),
            ResolveError::DataLastCallOrder { callee, params } => out
                .with_note(format!(
                    "every std free function takes its data first, so `{callee}` reads \
                     as the method it stands for: `{params}`"
                ))
                .with_help("move the data argument to the front".to_string()),
            ResolveError::ReservedCallName { name, kind } => out
                .with_note(
                    if gossamer_parse::builtin_macros::is_spawn_primitive(name) {
                        format!(
                            "`spawn(f)` is the one way to start a goroutine, so this {kind} \
                         would take concurrency away from every call in the file"
                        )
                    } else {
                        format!(
                            "`{name}(..)` expands where it is written, so this {kind} \
                         would have no way to be called"
                        )
                    },
                )
                .with_help(format!("give the {kind} a name of its own")),
            ResolveError::UnknownNamedArgument { .. }
            | ResolveError::DuplicateNamedArgument { .. }
            | ResolveError::PositionalAfterNamed
            | ResolveError::AmbiguousNamedArgument { .. }
            | ResolveError::NamedArgumentTarget { .. }
            | ResolveError::NonConstantDefault { .. } => self.named_argument_help(out),
            ResolveError::MissingRequiredArgument {
                missing,
                plural,
                optional,
            } => missing_argument_help(out, missing, *plural, optional),
            ResolveError::UnknownModulePath { path } => unknown_module_help(
                out,
                location,
                path,
                self.in_scope_candidate.as_deref(),
                self.use_decl,
            ),
            ResolveError::DuplicateItem { name } => out.with_help(format!(
                "rename or remove one `{name}` declaration in this module"
            )),
            ResolveError::DuplicateImport { name } => out.with_help(format!(
                "remove one import of `{name}`, or alias one with `as`"
            )),
            ResolveError::RemovedStdItem { replacement, .. } => out.with_help(format!(
                "`{replacement}` is the one spelling for this type; import it as \
                 `use std::collections::{replacement}`"
            )),
            ResolveError::UnknownStdItem { name, module } => {
                let exports = crate::stdlib_exports::stdlib_module_item_names(module);
                match suggest(name, exports.iter().copied(), 2) {
                    Some(known) => with_path_correction(
                        out,
                        location,
                        self.use_decl,
                        &format!("std::{module}::{known}"),
                    ),
                    None => out.with_help(format!(
                        "`gos doc std::{module}` lists what this module exports"
                    )),
                }
            }
            ResolveError::PrivateItem { name, module, kind } => out.with_help(format!(
                "`{name}` is declared without `pub`, so only `{module}` and its child \
                 modules can name it; write `pub(package)` on the {kind} to reach it \
                 from anywhere in this package, or `pub` to make it part of the \
                 package's public API"
            )),
            ResolveError::FieldDefaultReadsValue { field, name } => out.with_help(format!(
                "a default is evaluated before the value it fills exists, so `{field}`'s \
                 cannot read `{name}`; compute it where the value is built, or give \
                 `{field}` no default"
            )),
            ResolveError::OrPatternBindings { name } => out.with_help(format!(
                "bind `{name}` in every alternative, or match the alternatives in \
                 separate arms"
            )),
            ResolveError::GlobOfNonEnum { path } => out.with_help(format!(
                "`::*` imports every variant of an enum; import the items of `{path}` by \
                 name, as in `use {path}::{{a, b}}`"
            )),
            ResolveError::UppercaseBindingPattern { name, variant } => {
                let mut chars = name.chars();
                let lower: String = chars
                    .next()
                    .map(|first| first.to_lowercase().chain(chars).collect())
                    .unwrap_or_default();
                out.with_help(format!(
                    "a name no variant, struct, or const answers binds every value, so \
                     this arm would match whatever the others do not; write `{variant}` \
                     to match the variant, or `{lower}` to bind the value"
                ))
            }
            ResolveError::ReflectingCallWithoutType { name } => out.with_help(format!(
                "name the type in a turbofish, as in `{name}::<Point>(value)`: each call \
                 is specialised for the type it names, and the type is not inferred \
                 from the argument"
            )),
            ResolveError::UnreflectableType { name } => out.with_help(format!(
                "`typeInfo` reflects a struct's fields or an enum's variants; \
                 check that `{name}` is declared in this program and is not a \
                 unit struct, which has no fields"
            )),
            ResolveError::NotImported { name, module } => out
                .with_suggestion(Suggestion::replacement(
                    location,
                    format!("did you mean `{module}::{name}`?"),
                    format!("{module}::{name}"),
                ))
                .with_help(format!(
                    "a module's items are reached through a path or an import; add \
                     `use {module}::{name}` to name it directly"
                )),
            ResolveError::DependencyNotImported { .. }
            | ResolveError::DependencyModuleCollision { .. }
            | ResolveError::DependencyNameTaken { .. } => self.with_dependency_help(out),
            ResolveError::MissingModuleSource { name } => out.with_help(format!(
                "`mod {name};` names a module whose source the build never supplied; \
                 add `{name}.gos` (or `{name}/mod.gos`) beside the entry inside a \
                 project, or write the body inline as `mod {name} {{ ... }}`"
            )),
            ResolveError::AmbiguousVariant { name, enums } => out.with_help(format!(
                "{} declare a variant named `{name}`; write the enum, as in `{}::{name}`",
                enums
                    .iter()
                    .map(|e| format!("`{e}`"))
                    .collect::<Vec<_>>()
                    .join(" and "),
                enums.first().map_or("Enum", String::as_str)
            )),
            ResolveError::UnresolvedName { .. } => out,
            ResolveError::UsedInOwnInitializer { name } => out.with_help(format!(
                "`{name}` is declared by the `let` this expression initialises, and is in scope \
                 only after it; a line that starts with `||` continues the expression above it, \
                 so a closure written there is `(|| ..)`"
            )),
        }
    }
}

/// `true` when `path` is rooted at the compilation unit rather than at a
/// package: `crate`, `root`, `self` and `super` all anchor inside it.
pub(crate) fn is_relative_path(path: &str) -> bool {
    let head = path.split("::").next().unwrap_or(path);
    matches!(head, "crate" | "root" | "self" | "super")
}

/// Closest real standard library module path to `path`.
///
/// Compares the leaf segment as well as the whole path, so the common
/// mistake of omitting an intermediate namespace (`std::json` for
/// `std::encoding::json`) resolves to the module the user meant.
fn closest_module_path(path: &str) -> Option<&'static str> {
    let written = path.strip_prefix("std::").unwrap_or(path);
    if let Some(exact) = crate::STDLIB_MODULE_PATHS
        .iter()
        .find(|known| known.rsplit("::").next() == Some(written))
    {
        return Some(exact);
    }
    gossamer_diagnostics::suggest(written, crate::STDLIB_MODULE_PATHS.iter().copied(), 2)
}

/// Help and did-you-mean for a `break` / `continue` with no loop to act
/// on, or one naming a label no enclosing loop carries.
fn loop_control_help(
    out: gossamer_diagnostics::Diagnostic,
    location: gossamer_diagnostics::Location,
    error: &ResolveError,
) -> gossamer_diagnostics::Diagnostic {
    use gossamer_diagnostics::{Suggestion, suggest};

    let (keyword, label, in_scope) = match error {
        ResolveError::LoopControlOutsideLoop { keyword } => {
            return out.with_help(format!(
                "`{keyword}` acts on the innermost enclosing loop, so it needs one; move it \
                 inside a `loop`, `while`, or `for`"
            ));
        }
        ResolveError::UnknownLoopLabel {
            keyword,
            label,
            in_scope,
        } => (keyword, label, in_scope),
        // Only the two loop-control errors reach here.
        _ => return out,
    };
    let out = if in_scope.is_empty() {
        out.with_help(format!(
            "no enclosing loop carries a label; write `'name: loop {{ .. }}` on the \
             loop `{keyword}` should act on, or drop the label"
        ))
    } else {
        out.with_help(format!(
            "labels in scope here: {}",
            in_scope
                .iter()
                .map(|name| format!("`'{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    };
    match suggest(label, in_scope.iter().map(String::as_str), 2) {
        Some(best) => out.with_suggestion(Suggestion::replacement(
            location,
            format!("did you mean `'{best}`?"),
            format!("{keyword} '{best}"),
        )),
        None => out,
    }
}
