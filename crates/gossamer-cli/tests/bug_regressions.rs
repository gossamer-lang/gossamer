#![allow(missing_docs)]

// Regression tests covering shapes that previously crashed.

include!("bug_regressions/core.rs");
include!("bug_regressions/runtime_codegen.rs");
include!("bug_regressions/vec_inplace.rs");
include!("bug_regressions/autoderive_and_bindings.rs");
include!("bug_regressions/same_names.rs");
