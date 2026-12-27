//! Name resolution for the Gossamer compiler.
//! The resolver turns a parsed [`gossamer_ast::SourceFile`] into a
//! [`Resolutions`] side table keyed by `NodeId`, plus a vector of
//! [`ResolveDiagnostic`]s for any names that could not be resolved.
//! Name lookup runs in two passes over the top-level items of the crate
//! root. The first pass allocates [`DefId`]s and registers every item in
//! the module namespace so that forward references work. The second pass
//! walks each item body, pushing block/function/pattern scopes as it
//! goes, and records a [`Resolution`] for every path occurrence.
//! Imports brought in by `use` declarations are represented as
//! [`Resolution::Import`] and the consumer (HIR lowering) is responsible
//! for following the full module path externally. The resolver validates
//! canonical stdlib paths and registered external item imports so typos do not
//! silently introduce arbitrary tail aliases.

#![forbid(unsafe_code)]

mod def_id;
mod diagnostic;
mod external;
mod field_defaults;
mod named_args;
mod numeric_limits;
mod patterns;
mod resolutions;
mod resolver;
mod scope;
mod stdlib_exports;
mod synthetic_imports;

pub use gossamer_ast::cfg::{
    cfg_target_family, cfg_target_key, item_is_active, set_cfg_target_triple, set_test_cfg,
    test_cfg_enabled, without_inactive_items,
};

pub use def_id::{CrateId, DefId, DefIdGenerator, DefKind, ModId};
pub use diagnostic::{ResolveDiagnostic, ResolveError};
pub use field_defaults::fill_field_defaults;
pub use named_args::{
    DeferredMethodCall, StdParam, StdParams, resolve_deferred_method_arguments,
    resolve_named_arguments,
};
pub use numeric_limits::{LimitConstant, LimitLiteral, limit_constant};
pub use patterns::settle_single_name_patterns;
pub use resolutions::{FloatWidth, IntWidth, PrimitiveTy, Resolution, Resolutions};
pub use resolver::{project_dep_module_name, resolve_source_file};
pub use scope::{is_prelude_type, is_prelude_value};
pub use stdlib_exports::{
    STDLIB_MACRO_ITEMS, STDLIB_MANIFEST_ITEMS, STDLIB_MODULE_PATHS, STDLIB_MODULES,
    STDLIB_QUALIFIED, STDLIB_TYPE_ITEMS, canonical_stdlib_path, is_stdlib_item_path,
    is_stdlib_qualified, is_stdlib_type_item, is_stdlib_type_path, sole_stdlib_module_exporting,
    stdlib_macro_named, stdlib_module_item_names, stdlib_type_member_names,
};

pub use external::{
    BindingType, BindingVariantArm, ExternalItem, ExternalModule, all_external_module_paths,
    all_external_modules, clear_for_test, lookup_external_item, lookup_external_module,
    set_external_modules,
};
