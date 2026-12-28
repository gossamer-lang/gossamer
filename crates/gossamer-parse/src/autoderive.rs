#![forbid(unsafe_code)]

include!("autoderive/core.rs");
include!("autoderive/typeinfo_inline.rs");
include!("autoderive/reflect_paths.rs");
include!("autoderive/serde_derive.rs");
include!("autoderive/augment_entry.rs");
include!("autoderive/stdlib_wrappers.rs");
include!("autoderive/numeric_wrappers.rs");
include!("autoderive/assoc_consts.rs");
include!("autoderive/trait_defaults.rs");
include!("autoderive/self_paths.rs");
include!("autoderive/static_init.rs");
include!("autoderive/parse_rewrites.rs");
include!("autoderive/stdlib_surface.rs");
include!("autoderive/tests.rs");

#[path = "autoderive/primitive_surface.rs"]
mod primitive_surface;
use gossamer_abi::program_symbol::source_spelling;
use gossamer_ast::serde_attrs::{FieldDefault, SerdeField};
pub use primitive_surface::primitive_method_names;
use primitive_surface::{SourceTokens, synthesize_format_helpers, synthesize_primitive_surface};

#[path = "autoderive/iterator_adapters.rs"]
mod iterator_adapters;
use iterator_adapters::{
    rewrite_fallible_collect, splice_iterator_methods, synthesize_collect_helpers,
    synthesize_iterator_adapters,
};

#[path = "autoderive/operator_impls.rs"]
mod operator_impls;
use operator_impls::rewrite_operator_impls;
mod time_zone_data;
use time_zone_data::time_zone_data_wrapper;
pub use time_zone_data::{EmbeddedZones, set_embedded_zones};
