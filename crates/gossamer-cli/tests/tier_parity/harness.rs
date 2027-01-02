// Tier parity gate - VM, Cranelift JIT, LLVM release, LLVM debug.
//
// Every `.gos` source under `examples/` and
// `feature-testing-examples/` is run in the bytecode VM, the forced
// Cranelift JIT, and the LLVM AOT release binary, and the captured
// stdout / exit code must match. A justified subset also runs through
// the LLVM AOT *debug* binary, whose MIR profile, `opt`/`llc` levels,
// and integer-overflow semantics differ from release. The harness is
// the single source of truth for cross-tier behaviour: a regression in
// any backend turns this suite red.
//
// Examples needing CLI args, stdin, or running an HTTP server
// carry a row in `SPECS` describing the fixture. Server-style
// examples are bounded with a hard 60 s wall clock cap so a
// regression that hangs a tier cannot stall CI.
//
// `llvm_strict_lower_group_N` builds every spec with `gos build
// --release` on its own, surfacing an LLVM lowering gap (a hard build
// error) distinct from an output-level parity failure.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::par_map_ordered;

// Ceiling for a single fixture's tier run, sized to catch a genuine hang
// (an infinite loop lowers to the same never-returns shape) while tolerating
// a saturated machine: under `cargo test --workspace` this walk runs beside
// every other crate's tests, so a fixture that builds and runs in well under a
// second standalone (e.g. an `-O3` monomorphising build) can still be starved
// for tens of seconds. Five minutes leaves ample headroom for the load without
// letting a real hang run unbounded.
const PER_RUN_TIMEOUT: Duration = Duration::from_mins(5);

fn gos_bin() -> PathBuf {
    PathBuf::from(env::var("CARGO_BIN_EXE_gos").expect("CARGO_BIN_EXE_gos"))
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn fresh_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!(
        "gos-parity-{pid}-{n}-{tag}",
        pid = std::process::id(),
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    Vm,
    /// `gos run` with `GOS_JIT=0`: the bytecode VM with no native
    /// promotion at all. The default `Vm` tier JITs at the usual
    /// threshold, so this is the only column that proves the pure
    /// interpreter - the tier `comptime` folds on.
    Bytecode,
    Cranelift,
    Llvm,
    /// `gos build` without `--release`: a different MIR optimisation
    /// profile, `opt -O1` + `llc -O0` instead of `-O3`, and panicking
    /// (rather than wrapping) integer overflow.
    LlvmDebug,
}

impl Tier {
    fn label(self) -> &'static str {
        match self {
            Tier::Vm => "vm",
            Tier::Bytecode => "bytecode",
            Tier::Cranelift => "cranelift",
            Tier::Llvm => "llvm",
            Tier::LlvmDebug => "llvm-debug",
        }
    }
}

struct Spec {
    /// Path relative to the workspace root.
    path: &'static str,
    /// Args appended after the source on `gos`, or passed
    /// directly to the compiled binary.
    args: &'static [&'static str],
    /// Stdin to feed to every tier's run.
    stdin: &'static [u8],
    /// Stdout is non-deterministic; compare line multisets only.
    nondeterministic: bool,
    /// Allow non-zero exit, which must still match across tiers.
    allow_nonzero: bool,
    /// Skip parity entirely; the VM still has to run cleanly.
    skip_parity: Option<&'static str>,
    /// Skip everything (including the VM run) with a reason.
    skip_all: Option<&'static str>,
    /// Skip the debug-AOT tier only, with the reason the fixture is
    /// expected to read differently there (debug builds panic on
    /// integer overflow where release wraps).
    skip_debug_aot: Option<&'static str>,
    /// HTTP-server fixture: spawn, wait for the address it announces,
    /// send a probe, kill, compare the probe response across tiers.
    server: Option<ServerFixture>,
    /// Text every tier's stderr must hold, for a fixture whose point is the
    /// message it stops with.
    stderr_contains: Option<&'static str>,
}

#[derive(Clone, Copy)]
struct ServerFixture {
    /// Probe path, e.g. `/health`.
    probe_path: &'static str,
}

const fn spec(path: &'static str) -> Spec {
    Spec {
        path,
        args: &[],
        stdin: &[],
        nondeterministic: false,
        allow_nonzero: false,
        skip_parity: None,
        skip_all: None,
        skip_debug_aot: None,
        server: None,
        stderr_contains: None,
    }
}

/// The stop a borrowed iterator over a vector changed under it ends in.
const STRUCTURALLY_MUTATED: &str = "borrowed Vec source was structurally mutated during iteration";

/// The stop every exclusive-access fixture's overlap ends in, on every tier.
const OVERLAPPING_GRID: &str = "overlapping access to `grid`: a call holds `&mut` to one of its \
                                elements, so nothing else may use `grid` until that call returns \
                                (GT0153)";

const SPECS: &[Spec] = &[
    // --- examples/ ---
    spec("examples/archive_zip.gos"),
    spec("examples/big_numbers.gos"),
    spec("examples/collection_patterns.gos"),
    spec("examples/compress_demo.gos"),
    spec("examples/crypto_hashing.gos"),
    spec("examples/derive.gos"),
    spec("examples/edge_nan_propagation.gos"),
    spec("examples/encoding_codecs.gos"),
    spec("examples/generic_struct.gos"),
    spec("examples/json_structs.gos"),
    spec("examples/semicolon_separators.gos"),
    spec("examples/tuples.gos"),
    spec("examples/vec_literals.gos"),
    spec("examples/binary_search.gos"),
    spec("examples/map_hashable_keys.gos"),
    spec("examples/bubble_sort.gos"),
    spec("examples/caesar_cipher.gos"),
    spec("examples/defer_cleanup.gos"),
    spec("examples/par_map_mandelbrot.gos"),
    spec("examples/par_reduce_stats.gos"),
    Spec {
        args: &[
            "--name",
            "jane",
            "--port",
            "9000",
            "--verbose",
            "alpha",
            "beta",
        ],
        ..spec("examples/cli_args.gos")
    },
    // A trait implemented for every kind of receiver a program can name. A
    // scalar carries its own type to the call, so several scalar impls of one
    // trait pick by receiver; every other type reaches a method as a handle.
    // What a copy of a container-holding value is for: a callee that only
    // reads a by-value container reads the caller's storage, a struct literal
    // copies its field only while the value it was built from is still named,
    // and a goroutine answers a float through a float register.
    spec("feature-testing-examples/aggregate_copy_elision_semantics.gos"),
    spec("feature-testing-examples/trait_impl_receiver_types.gos"),
    // A built-in type's own surface answers a name it carries, and an `impl`
    // block answers one it does not, so which body a call reaches follows from
    // the receiver's type rather than from which spelling was written last.
    spec("feature-testing-examples/builtin_impl_precedence.gos"),
    // A field-less struct carried in an `Option` or a `Result` and taken out
    // by `unwrap`, `?`, `match`, and `if let` in a compiled body.
    spec("feature-testing-examples/zero_sized_payloads.gos"),
    // A `Vec` taken out of a lent carrier and answered inside a new one,
    // then stored in a returned struct's field.
    spec("feature-testing-examples/lent_payload_rewrapped.gos"),
    // A `&self` method reads its receiver the same way whichever spelling the
    // body uses: `*self` is the explicit load and a bare `self` is the same
    // read written shorter, so an operator, a comparison, and a method call on
    // `self` all answer what the receiver names rather than where it lives.
    spec("feature-testing-examples/ref_self_receiver_reads.gos"),
    // Character and byte reads over the same content. `s[i]` counts Unicode
    // scalars and `s.byte_at(i)` counts bytes, so a string outside ASCII
    // answers two different sequences, and a read past the first index block
    // starts from a recorded offset rather than from the content's start.
    spec("feature-testing-examples/string_scan_index.gos"),
    // A generic reaches its call site as a copy specialised for the types it
    // was called with: its element reads, its register classes, and the
    // callable it takes all follow the instantiation rather than an opaque
    // parameter slot.
    spec("feature-testing-examples/generic_specialisation.gos"),
    // A generic body compares, orders, renders, hashes, and sorts the values
    // it is instantiated with as the concrete body would, and a closure handed
    // to a generic function or method takes its parameter types from the
    // signature before its body is checked.
    spec("feature-testing-examples/generic_structural_ops.gos"),
    spec("feature-testing-examples/generic_method_closures.gos"),
    // A generic struct renders through a formatter made for its own type
    // arguments, directly or inside a container.
    spec("feature-testing-examples/generic_struct_rendering.gos"),
    // Sequences order lexicographically, element by element.
    spec("feature-testing-examples/vec_ordering.gos"),
    spec("feature-testing-examples/vec_copy_on_write.gos"),
    spec("feature-testing-examples/vec_copy_on_write_paths.gos"),
    // A `for` over a lazy adapter chain pulls one element per turn, so each
    // callback runs just before its body and a `break` ends the pulling.
    spec("feature-testing-examples/lazy_for_adapters.gos"),
    spec("feature-testing-examples/triple_quoted_strings.gos"),
    // A field-less struct is the zero-slot aggregate: it compares, orders,
    // renders, keys a map, and pads a tuple element identically on every
    // tier, whether it is spelled `Marker` or `Empty {}`.
    spec("feature-testing-examples/unit_struct_values.gos"),
    // `env::vars()` crosses the C-ABI as a Map<String, String>. The
    // fixture reads back only names it set itself, so the transcript is
    // host-independent whatever else the environment carries.
    spec("feature-testing-examples/env_vars.gos"),
    // `env::project_dir()` is the manifest's directory during a fold and
    // None at run time; the fixture only asserts the shape of the folded
    // path, so the transcript is host-independent.
    spec("feature-testing-examples/env_project_dir/main.gos"),
    // `break` / `continue` inside a loop over a map's pairs. The
    // map-pairs loop is lowered to its own counter walk, so it registers
    // the same break and continue targets the generic sequence loop does.
    spec("feature-testing-examples/map_loop_control_flow.gos"),
    // Assigning a whole element into a Vec of tuples or structs: the
    // element is a block of slots, not one word, and its reference-counted
    // children are handed over with the copy.
    spec("feature-testing-examples/vec_tuple_element_assign.gos"),
    // A closure called through its value coerces its arguments the way
    // a named callee does: a fixed array reaching a `&[T]` parameter
    // becomes a borrowing view rather than a flat buffer (#219).
    spec("feature-testing-examples/closure_slice_param.gos"),
    // Callback shorthands: a std free function named in value position
    // and a `$`-headed projection both stand for the closure that calls
    // them, so every tier sees the same closure.
    spec("feature-testing-examples/callback_shorthands.gos"),
    // A closure capture keeps the type of the value it holds, whatever
    // expression reaches it and whatever the closure returns. The env
    // slot is reference-counted by that type on the compiled tiers.
    spec("feature-testing-examples/closure_capture_types.gos"),
    // A binding declared without a value and assigned before every read,
    // including one a closure captures and writes.
    spec("feature-testing-examples/deferred_init.gos"),
    // A `for` loop walks the value its iterable held at the loop's start,
    // whatever its body does to the collection.
    spec("feature-testing-examples/for_mutated_source.gos"),
    // `Box::new(x)` answers `x` with its type, so a closure reading a boxed
    // value's fields lowers when stored in a field and called through it.
    spec("feature-testing-examples/closure_in_boxed_field.gos"),
    // The built-in checked conversion between integer types, at both ends
    // of each target's range.
    spec("feature-testing-examples/int_try_into.gos"),
    // `[weak o] || body` and a hand-written `downgrade()` capture: a
    // closure stored in the value it reads, and one outliving its value.
    spec("feature-testing-examples/weak_captures.gos"),
    spec("feature-testing-examples/owned_set_keys.gos"),
    spec("feature-testing-examples/window_writes.gos"),
    spec("feature-testing-examples/channel_ends_released.gos"),
    spec("feature-testing-examples/sync_map_imported.gos"),
    spec("feature-testing-examples/sync_map_typed.gos"),
    spec("feature-testing-examples/error_cause_methods.gos"),
    spec("feature-testing-examples/std_type_receivers.gos"),
    spec("feature-testing-examples/big_int_operators.gos"),
    spec("feature-testing-examples/collections_index_map_bit_set.gos"),
    spec("feature-testing-examples/bufio_writer_reader.gos"),
    spec("feature-testing-examples/time_add_date.gos"),
    spec("feature-testing-examples/float_try_into.gos"),
    spec("feature-testing-examples/float_total_cmp.gos"),
    spec("feature-testing-examples/runtime_backtrace.gos"),
    spec("feature-testing-examples/runtime_backtrace_methods.gos"),
    spec("feature-testing-examples/math_decimal.gos"),
    spec("feature-testing-examples/std_type_item_imports.gos"),
    // A panic hook runs for a goroutine's panic and for `main`'s; the
    // program still ends with status 101.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/panic_hook_closure.gos")
    },
    // A callable's `Result` / `Option` return crosses the indirect call
    // through its env blob as the two-word carrier the compiled body
    // answers, rather than as the first of those two words.
    spec("feature-testing-examples/callable_carrier_return.gos"),
    spec("feature-testing-examples/combinator_element_crossings.gos"),
    spec("feature-testing-examples/const_array_length.gos"),
    spec("feature-testing-examples/vec_eager_combinator_methods.gos"),
    spec("feature-testing-examples/combinator_element_kinds.gos"),
    spec("feature-testing-examples/debug_impl_dispatch.gos"),
    spec("feature-testing-examples/debugfmt_nested_adts.gos"),
    spec("feature-testing-examples/display_impl_dispatch.gos"),
    spec("feature-testing-examples/jit_admission_shapes.gos"),
    spec("feature-testing-examples/sequence_method_compilability.gos"),
    spec("feature-testing-examples/unit_main_goroutine_drain.gos"),
    // Structured concurrency. Both fixtures print only after the cohort
    // they describe has finished, so their transcripts are determined
    // even though the work inside them is concurrent.
    spec("feature-testing-examples/cohort_basics.gos"),
    spec("feature-testing-examples/cohort_cancel.gos"),
    spec("feature-testing-examples/cohort_join_outcome.gos"),
    spec("examples/structured_concurrency.gos"),
    spec("feature-testing-examples/jit_map_local_promotion.gos"),
    // The same promotion for a map keyed by a tuple, struct, String-bearing
    // tuple, or fixed array: the content-hashing key path is native, so a hot
    // body holding one compiles instead of pinning its whole call tree to
    // bytecode.
    spec("feature-testing-examples/jit_aggregate_key_map_promotion.gos"),
    spec("feature-testing-examples/string_append_self_consuming.gos"),
    // `to_string` and `join` render through the same formatter `{}` uses, for
    // every element shape either reaches.
    spec("feature-testing-examples/display_rendering.gos"),
    // `zip` pairs its sequences in the order the call writes them, and each
    // half keeps its own element type.
    spec("feature-testing-examples/zip_pair_elements.gos"),
    // A `Vec<String>` membership result computed beside a range-`for` in
    // the same body survives the loop. The JIT is the tier at risk: the
    // counted loop and the earlier call compete for the same frame slots.
    spec("feature-testing-examples/vec_contains_before_range_loop.gos"),
    // A user `impl` method wins over a builtin of the same name. An enum
    // value carries only its variant name at run time, so the receiver's
    // type has to come from the call site.
    spec("feature-testing-examples/enum_method_dispatch_and_generics.gos"),
    spec("feature-testing-examples/enum_tuple_payload_collections.gos"),
    spec("feature-testing-examples/enum_carrier_payload.gos"),
    spec("feature-testing-examples/lazy_iter_element_classes.gos"),
    spec("feature-testing-examples/container_impl_and_literals.gos"),
    spec("feature-testing-examples/container_in_tuple_array_vec.gos"),
    spec("feature-testing-examples/container_from_packed_and_float_vecs.gos"),
    spec("feature-testing-examples/array_repeat_container_elements.gos"),
    spec("feature-testing-examples/user_type_named_box.gos"),
    spec("feature-testing-examples/carrier_unwrap_or_else.gos"),
    spec("feature-testing-examples/char_escape_literals.gos"),
    spec("feature-testing-examples/by_value_container_semantics.gos"),
    // An indexed carrier store hands the sequence its own share of the
    // payload, so a later allocation cannot land on a block an element
    // still names.
    spec("feature-testing-examples/carrier_element_store_ownership.gos"),
    // A carrier payload no flat tag names renders through the descriptor
    // walk, which measures the slots each element spans.
    spec("feature-testing-examples/carrier_payload_debug_shapes.gos"),
    // A carrier nested in a carrier lives in a counted box that owns the
    // inner payload, and every reader of the inner carrier takes its own
    // share of what the box still holds.
    spec("feature-testing-examples/nested_carrier_boxes.gos"),
    // A carrier handed to a Gossamer function stays the caller's; the callee
    // takes a share only for a payload it hands on.
    spec("feature-testing-examples/carrier_params_and_extractions.gos"),
    // An integer declared `u64` / `usize` keeps its digits in JSON text and
    // reads back through `json::as_u64`; a map keyed by an integer, a `bool`,
    // or a `char` renders its keys as member names.
    spec("feature-testing-examples/json_unsigned_and_map_keys.gos"),
    // Typed decode error paths, extended serde attributes, any-type targets,
    // and schema-free navigation (0.80.0).
    spec("feature-testing-examples/json_decode_error_paths.gos"),
    spec("feature-testing-examples/json_serde_attributes_extended.gos"),
    spec("feature-testing-examples/json_typed_targets.gos"),
    spec("feature-testing-examples/json_dynamic_navigation.gos"),
    // A struct's members written in one step: every member kind, escapes,
    // renamed keys past one piece's length, and more members than one row.
    spec("feature-testing-examples/json_encode_member_rows.gos"),
    // A list matched out of a call's result and handed on is the callee's own,
    // whoever else still holds it.
    spec("feature-testing-examples/matched_payload_handed_on.gos"),
    // Elements narrower than a word, collected from an iterator a function took.
    spec("feature-testing-examples/packed_pairs_through_iterators.gos"),
    // A name a function body declares, before and after its declaration.
    spec("feature-testing-examples/nested_item_order.gos"),
    spec("feature-testing-examples/struct_field_shorthand.gos"),
    spec("feature-testing-examples/runtime_max_procs.gos"),
    spec("feature-testing-examples/encoding_api_surface.gos"),
    spec("feature-testing-examples/carrier_fold_combinators.gos"),
    spec("feature-testing-examples/user_module_shadows_serde_calls.gos"),
    spec("feature-testing-examples/carrier_payload_display.gos"),
    // A `Map` field owns its table outright, so every struct built from, copied
    // from, or handed a map reads its own; a lent carrier pushed into a `Vec`
    // gives the vector a share of its own.
    spec("feature-testing-examples/map_field_ownership.gos"),
    // A struct payload is owned by its carrier's box, so one carrier can be
    // taken apart any number of times and a dropped one gives its fields back.
    spec("feature-testing-examples/carrier_struct_payload_ownership.gos"),
    // An iterator method chain compiles to one loop; stage order, short
    // circuits, and closure call counts match the runtime iterator's.
    spec("feature-testing-examples/iter_method_fusion.gos"),
    // `Self` in impl paths, literals, and patterns; a program's own `Unit`;
    // generic and `Option`-held function items as callables.
    spec("feature-testing-examples/self_unit_and_generic_callbacks.gos"),
    // Lane vectors: wrapping integer lanes, width-wrapped shifts, NaN and
    // signed-zero min/max, and a fixed reduction tree agree on every tier.
    spec("feature-testing-examples/simd_lanes.gos"),
    spec("feature-testing-examples/simd_bytes.gos"),
    spec("feature-testing-examples/simd_surface.gos"),
    // A const generic lane kernel folds in the same tree at every lane count,
    // and a `[T; N]` result is released by the caller that receives it.
    spec("feature-testing-examples/simd_const_generic_kernels.gos"),
    // Lane windows load from and store into a sequence after one check of the
    // whole window, sized by a literal or a const generic lane count.
    spec("feature-testing-examples/simd_load_store.gos"),
    // A window past the end panics before any lane is written.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/simd_store_window_panic.gos")
    },
    // An `f32` in array, field, tuple, and `Vec` slots keeps one width on every
    // tier; a decoded struct keeps its `Vec` fields past the unwrap.
    spec("feature-testing-examples/f32_storage_and_decoded_vec_fields.gos"),
    // Errors are reclaimed from every holder, `map` / `map_err` give back the
    // payload they hand on, and an error read from a `Vec` renders as one.
    spec("feature-testing-examples/error_cell_ownership.gos"),
    // Pairs from `enumerate` / `zip`, mapped tuples, and tuples read from a
    // `Vec` run through every lazy adapter and loop.
    spec("feature-testing-examples/lazy_pair_streams.gos"),
    // Positional stages fused into one loop keep the runtime iterator's
    // pulls and closure calls.
    spec("feature-testing-examples/iter_positional_fusion.gos"),
    // Search terminals, while-stages, `filter_map`, and `bytes()` fused into
    // one loop keep the runtime iterator's pulls and closure calls.
    spec("feature-testing-examples/iter_search_fusion.gos"),
    spec("feature-testing-examples/iter_map_fusion.gos"),
    spec("feature-testing-examples/iter_generic_fusion.gos"),
    spec("feature-testing-examples/vec_keyed_map_operations.gos"),
    spec("feature-testing-examples/unwrap_or_aggregate_payload.gos"),
    spec("feature-testing-examples/container_element_reads.gos"),
    spec("feature-testing-examples/narrow_int_tuple_format.gos"),
    spec("feature-testing-examples/sequence_tuple_format.gos"),
    spec("feature-testing-examples/heap_scalar_elements.gos"),
    spec("feature-testing-examples/unwrap_recursive_carrier_payload.gos"),
    spec("feature-testing-examples/read_only_row_bindings.gos"),
    spec("feature-testing-examples/inclusive_range_indexing.gos"),
    spec("feature-testing-examples/field_disjoint_holders.gos"),
    spec("feature-testing-examples/enum_handle_vec_walk.gos"),
    spec("feature-testing-examples/carrier_payload_views.gos"),
    spec("feature-testing-examples/byte_append_loops.gos"),
    spec("feature-testing-examples/descending_swap_loops.gos"),
    spec("feature-testing-examples/stored_node_shares.gos"),
    spec("feature-testing-examples/vec_with_capacity_reserves.gos"),
    // A typed `Map::with_capacity` binding counts, reads, and measures like
    // one built by `Map::new()`.
    spec("feature-testing-examples/map_with_capacity_typed.gos"),
    // A `const` / `static` initializer that calls an associated function
    // evaluates on the VM once functions are loaded, as it does compiled.
    spec("feature-testing-examples/const_initializer_calls_associated_fn.gos"),
    // A struct a thread-isolated goroutine's closure captures, and a struct
    // sent on a channel, count their `String` / `Vec` shares atomically while
    // eight OS threads copy and drop them at once.
    spec("feature-testing-examples/shared_struct_captures.gos"),
    // Closures held by a `Vec`, a `Map`, a `Deque`, and a struct field in a
    // `Vec` own their environments; element stores, `remove`, `pop`, and
    // `unwrap_or` hand a callable over with a share of its own.
    spec("feature-testing-examples/callable_containers.gos"),
    // A struct sent on a channel owns its heap fields in the copy the queue
    // carries, and a carrier field matched out of a struct hands its payload
    // over.
    spec("feature-testing-examples/chan_struct_owned_fields.gos"),
    spec("feature-testing-examples/hoisted_field_reads.gos"),
    spec("feature-testing-examples/field_reference_writes.gos"),
    // `&mut seq[lo..hi]` windows as arguments, receivers, and named bindings
    // over a Vec, a fixed array, an array field, and a nested row, plus named
    // element places whose indexes are taken where they are named.
    spec("feature-testing-examples/mutable_windows.gos"),
    // Two windows of one sequence in one call that overlap panic with the
    // same report before the call runs.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/mutable_windows_overlap.gos")
    },
    // `par_chunks_mut` hands disjoint chunk windows to a callback on the
    // pool's workers.
    spec("feature-testing-examples/par_chunks_mut.gos"),
    // Running sums in counted loops, which release builds prove in range by
    // the loop's trip count, and one whose terms overflow it.
    spec("feature-testing-examples/bounded_sums.gos"),
    // Two `#[cfg]` variants of one function declare it once per target.
    spec("feature-testing-examples/cfg_platform_variants.gos"),
    // `unsafe extern "C"` calls: scalars, slices, windows, arrays, errno.
    spec("feature-testing-examples/ffi_calls.gos"),
    // `#[repr(C)]` struct parameters copied through their C layout.
    spec("feature-testing-examples/ffi_structs.gos"),
    // Pointers, out-parameters, foreign memory, a C callback, and a handle,
    // over the platform C library.
    spec("feature-testing-examples/ffi_pointers_callbacks.gos"),
    // Lane windows read foreign memory through an `ffi::View`.
    spec("feature-testing-examples/simd_load_view.gos"),
    spec("feature-testing-examples/simd_whole_vector.gos"),
    // `std::term`, `std::os::fd`, signal numbers, widths, the image byte
    // bridge, and `runtime::at_exit`.
    spec("feature-testing-examples/terminal_and_exit_surface.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/bounded_sum_overflow.gos")
    },
    spec("feature-testing-examples/nested_row_tables.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/nested_row_table_oob.gos")
    },
    spec("feature-testing-examples/packed_struct_layout.gos"),
    spec("feature-testing-examples/packed_enum_field_writes.gos"),
    // `Vec<u8>` reductions read packed bytes, and a lazy `filter_map` calls
    // its callback one element per pull.
    spec("feature-testing-examples/narrow_and_lazy_combinators.gos"),
    // Every goroutine blocks at some point here; a pending handoff is
    // progress, so none of it reads as a deadlock.
    spec("feature-testing-examples/channel_progress_not_deadlock.gos"),
    // Waiters outnumber the scheduler's workers, so the group only
    // completes if a wait parks its goroutine instead of holding a worker.
    spec("feature-testing-examples/waitgroup_many_waiters.gos"),
    // A by-reference parameter reaches the caller's own storage from every
    // call site, while a by-value one still takes its own copy.
    spec("feature-testing-examples/mut_ref_aggregate_args.gos"),
    // A fixed-array parameter is a flat block of slots on every tier, so a
    // promoted body indexes it the same way the interpreter does and a
    // `&mut` one writes through to the caller's array.
    spec("feature-testing-examples/fixed_array_params.gos"),
    // A cancelled context ends a sleep and a group wait at once, and each
    // reports which of the two outcomes it saw.
    spec("feature-testing-examples/context_aware_waits.gos"),
    // Cancellation, inheritance, deadlines, done-channel readiness, and a
    // cancellation-aware receive answer the same on every tier, whether the
    // context node lives in the interpreter's registry or the runtime's.
    spec("feature-testing-examples/context_lifecycle.gos"),
    // A context handle names one context for as long as it is held: a
    // cancelled one never revives and never cancels a context minted after
    // it, and a deadline cancelled early leaves nothing that fires later.
    spec("feature-testing-examples/context_handle_identity.gos"),
    // A lock stays alive for every holder - a closure, a field, a `Vec`, a
    // goroutine, one that panics - and is freed with the last.
    spec("feature-testing-examples/sync_rwlock_lifetimes.gos"),
    spec("feature-testing-examples/sync_rwlock_values.gos"),
    // A `MutexCell` of any type keeps its value when an update panics.
    spec("feature-testing-examples/mutex_cell_values.gos"),
    spec("feature-testing-examples/mutex_cell_update_rollback.gos"),
    // An update whose only write is its last step keeps no undo record, and
    // still leaves the map as it was when it panics before that write.
    spec("feature-testing-examples/mutex_cell_write_last.gos"),
    // A panic releases exactly what its frame holds at that call, `Drop`
    // values included, on every tier.
    spec("feature-testing-examples/unwind_site_releases.gos"),
    // A frame holding more values than one mask word names releases each
    // of them, the last word's top bit included.
    spec("feature-testing-examples/unwind_wide_site_releases.gos"),
    // A collection built from an array of counted values takes a share of
    // each, so the array and the collection each give back their own.
    spec("feature-testing-examples/collections_from_counted_arrays.gos"),
    // A struct key's counted fields, a one-word `Option` of a struct among
    // them, keep their shares through a map insert that consumes the key.
    spec("feature-testing-examples/map_struct_keys_counted_fields.gos"),
    // A struct part of a looped tuple, a `&mut Option` a call reads, an
    // `Err` passed through `and_then`, and a heap sent over a channel each
    // keep their own shares.
    spec("feature-testing-examples/counted_values_through_calls.gos"),
    // A vector of `http::Response` reads and writes its elements as handles.
    spec("feature-testing-examples/vec_of_http_responses.gos"),
    // A copy whose source is never read again moves the source's shares,
    // and one on a branch leaves the source's own share where it was.
    spec("feature-testing-examples/copies_of_dead_sources.gos"),
    // An enum whose variants carry closures is stored by value: its closure
    // fields keep their environments' counts like a struct's.
    spec("feature-testing-examples/enum_closure_payloads.gos"),
    // A vector handed on out of a dying enum node, and a lent aggregate
    // field, leave every holder its own value.
    spec("feature-testing-examples/lent_payload_handover.gos"),
    // A request is a counted value: builders, field writes, stores, and
    // goroutines each keep the request they were given.
    spec("feature-testing-examples/http_request_counted_values.gos"),
    // A `json::Value` a function was lent and answers back is freed once.
    spec("feature-testing-examples/json_value_returned_param.gos"),
    // A comptime region reads a const a `comptime fn` initialized.
    spec("feature-testing-examples/comptime_const_reads.gos"),
    // A trait default body names what the trait's own module sees.
    spec("feature-testing-examples/trait_default_home_module.gos"),
    // Each byte buffer reads back its own bytes on the VM's fast path.
    spec("feature-testing-examples/u8vec_two_buffers.gos"),
    // Reflection over a struct, a tuple struct, an enum, and a generic type
    // at two instantiations, all folded during compilation.
    spec("feature-testing-examples/typeinfo_enums_and_generics.gos"),
    // A nominal alias is a checker-only distinction over an unchanged
    // runtime value, so every tier must produce the representation's
    // behaviour and the identical output.
    spec("feature-testing-examples/opaque_nominal_alias.gos"),
    // Profiles are rendered by one implementation in the runtime, so the
    // shape assertions hold on every tier even though the sample counts
    // behind them differ run to run.
    spec("feature-testing-examples/pprof_profiles.gos"),
    // Recursion that genuinely consumes stack reports the same GX0008 and
    // the same exit status whether the VM refused the call or the guard
    // page caught the frame.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/stack_overflow_parity.gos")
    },
    // The same on a spawned goroutine's own stack: compiled recursion runs
    // into the band below the goroutine's recursion budget.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/goroutine_stack_overflow.gos")
    },
    // Copy-update carries every unnamed field from the base and leaves the
    // base usable, including through String and Vec fields.
    spec("feature-testing-examples/struct_copy_update.gos"),
    // Fan-in, fan-out, pipeline, and many-channel shapes at counts that hold
    // far more workers than the pool starts with.
    spec("feature-testing-examples/concurrency_stress_shapes.gos"),
    // Lazy adapters answer with an iterator and terminals materialise, from
    // a Range receiver as much as an Iterator one.
    spec("feature-testing-examples/iterator_lazy_model.gos"),
    // A `&self` / `&mut self` impl on a primitive receives an address, from a
    // local, an element, a loop binding, or a resolved type parameter.
    spec("feature-testing-examples/trait_impl_primitive_receiver.gos"),
    // An identity update inside a loop keeps the accumulator and the loop
    // itself, through plain, `if`, `match`, `Option`, and enum arms.
    spec("feature-testing-examples/identity_update_in_loop.gos"),
    // The `std::iter` free functions hand back what they declare, including
    // the pair-splitting, element-typed, and accumulator-first shapes.
    spec("feature-testing-examples/iter_free_function_contracts.gos"),
    // `iter()` answers with an iterator on every collection that offers one;
    // `to_vec` is the spelling that materialises.
    spec("feature-testing-examples/collection_iter_contracts.gos"),
    // The `std::fs` and `std::env` surface a program can rely on regardless
    // of host. Registered here so the CI matrix runs them on Linux x64,
    // Linux arm64, macOS arm64, and Windows x64.
    spec("feature-testing-examples/stdlib_fs_portable.gos"),
    spec("feature-testing-examples/stdlib_env_portable.gos"),
    // The channel contract: rendezvous, capacity, close-then-drain, and
    // `select` arm order with a non-blocking `default`.
    spec("feature-testing-examples/channel_semantics_conformance.gos"),
    spec("feature-testing-examples/keyword_and_default_arguments.gos"),
    spec("examples/concurrency.gos"),
    spec("examples/control_flow.gos"),
    spec("examples/data_structures.gos"),
    spec("examples/digit_sum.gos"),
    spec("examples/environment.gos"),
    spec("examples/errors.gos"),
    // Entry-point `Err` must print to stderr and exit nonzero identically on
    // every tier (not silently succeed on `gos` while `gos build` exits 1).
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/entry_result_err.gos")
    },
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/entry_toplevel_err.gos")
    },
    // `fs::read_to_string` on a missing path must return `Err` on every tier,
    // not a silent `Ok("")` on the native tier.
    spec("feature-testing-examples/fs_read_to_string_missing.gos"),
    spec("examples/factorial.gos"),
    spec("examples/fibonacci.gos"),
    spec("examples/file_io.gos"),
    spec("examples/fizz_buzz.gos"),
    spec("examples/fnv_hash.gos"),
    spec("examples/function_piping.gos"),
    spec("examples/gcd.gos"),
    Spec {
        nondeterministic: true,
        skip_parity: Some(
            "goroutine completion count differs across tiers under scheduling pressure",
        ),
        ..spec("examples/go_spawn.gos")
    },
    Spec {
        args: &["needle"],
        stdin: b"alpha line\nneedle hidden here\nanother needle\nclosing\n",
        ..spec("examples/grep.gos")
    },
    spec("examples/hello_world.gos"),
    spec("examples/json_derive_test.gos"),
    spec("examples/line_count.gos"),
    spec("examples/linked_list.gos"),
    // Lists the live working directory and prints each entry's mtime, so the
    // output depends on filesystem state that differs between the sequential
    // per-tier runs (running `gos` writes a `.gos-cache`, mtimes advance) -
    // it cannot be a stable cross-tier stdout comparison. Still runs on the VM
    // for the crash check; only the parity diff is skipped.
    Spec {
        skip_parity: Some(
            "lists the live cwd with per-entry mtimes; output varies run-to-run and between tiers",
        ),
        ..spec("examples/list_dir.gos")
    },
    spec("examples/mime_demo.gos"),
    spec("examples/netip_demo.gos"),
    spec("examples/os_user_demo.gos"),
    spec("examples/prime_check.gos"),
    spec("examples/range_sum.gos"),
    spec("examples/regex.gos"),
    spec("examples/reverse_string.gos"),
    spec("examples/shapes.gos"),
    spec("examples/sleep_demo.gos"),
    spec("examples/temperature.gos"),
    Spec {
        skip_parity: Some(
            "fn main is empty stub - coverage comes from `gos test examples/testing.gos`",
        ),
        ..spec("examples/testing.gos")
    },
    spec("examples/toml_demo.gos"),
    spec("examples/url_escape_demo.gos"),
    Spec {
        // v4/v7 produce fresh random / time-ordered values each run;
        // exit code is 0 and the format checks (lengths, validity,
        // normalize, simple) deterministic across tiers - but the
        // raw stdout bytes differ run-to-run.
        nondeterministic: true,
        ..spec("examples/uuid_demo.gos")
    },
    spec("examples/vowel_count.gos"),
    Spec {
        server: Some(ServerFixture {
            probe_path: "/health",
        }),
        ..spec("examples/web_server.gos")
    },
    spec("examples/word_count.gos"),
    // --- feature-testing-examples/ ---
    // `os::args()` must hand back owned, refcounted gos strings: cloning
    // one arg while others are live must not corrupt any of them. The
    // first arg ("Qwen3.6-35B") is held while the rest are cloned in a
    // loop, the classic shape that exposed raw-argv-pointer corruption.
    Spec {
        args: &["Qwen3.6-35B", "a", "b", "c", "d"],
        ..spec("feature-testing-examples/os_args_clone_roundtrip.gos")
    },
    // The arguments belong to the process, so a goroutine reads the list the
    // main goroutine reads. Held per thread they would answer empty on every
    // goroutine but the first, and would do it on one tier and not the others.
    Spec {
        args: &["alpha", "beta", "gamma"],
        ..spec("feature-testing-examples/program_args_in_goroutine.gos")
    },
    // Phase 7A: the compiled tiers inline the `Vec<(i64,f64)>` scalar-projection
    // get (`table[j].1`) and `buf.set_byte` on the call route; the LCG-driven
    // probe sum must match the VM's opaque-call path bit-for-bit.
    spec("feature-testing-examples/p7_fasta_probe.gos"),
    // Phase 7B: `*out += format!("{}", n)` on an enum-payload binding fuses to a
    // direct append, and `?`-heavy code inlines the Result i128 carrier bit-ops.
    spec("feature-testing-examples/p7_deref_format.gos"),
    // Phase 7C: `seq.substring(i, i+k)` + `m.inc(kmer)` fuses to the borrowed
    // map probe on the compiled tiers; counts must match the VM's alloc path.
    spec("feature-testing-examples/p7_substring_inc.gos"),
    // Typed i64 for-range loops: fused back-edges, constant operands, the
    // accumulator write-back, continue/break/label routing, and empty/
    // single-iteration bounds must stay bit-identical across tiers.
    spec("feature-testing-examples/loop_arith_fusion.gos"),
    // `iter::` combinator chains over integer ranges fuse to a single loop
    // with the stage/terminal closures inlined (filter/map/sum_by/sum/
    // count/product/fold/for_each/any/all). Every fused shape must produce
    // the same result the eager combinator path would across all tiers.
    spec("feature-testing-examples/iter_pipeline_fusion.gos"),
    // `static mut` scalar load/store lowered natively: an LCG advances a
    // static-mut seed in a helper while `main`'s hot loop is JIT-promoted.
    // The compiled backing cell and the VM's shared cell must agree, and the
    // static must not poison whole-module JIT the way the VM-only decline did.
    spec("feature-testing-examples/static_mut_hot_loop.gos"),
    // A recursive Box-enum cloned in a loop (the original stays live) must
    // retain each iteration's clone; the loop-carried read must not be
    // move-elided. Covers the sequential and goroutine-shared (captured) paths
    // that double-freed the enum's nodes and corrupted the heap at exit.
    spec("feature-testing-examples/rc_loop_carried_clone.gos"),
    // A Vec a runtime call just built binds without a copy, in loops and
    // out; writes stay local, kept bindings stay intact, and an answer that
    // aliases shared storage is still copied before it is written.
    spec("feature-testing-examples/runtime_minted_vec_binding.gos"),
    // Byte-packed `[u8]` storage (stride 1): array index, byte-array slice,
    // Vec<u8> push, iteration, and high-bit zero-extension must be
    // bit-identical across tiers (the unbounded-cache memory fix).
    spec("feature-testing-examples/byte_vec_packed.gos"),
    // A `Vec<u8>` reaches a builtin in whichever representation the VM chose
    // for it, and the byte-taking APIs - push_utf8, the utf8 helpers, the
    // bytes helpers, the encoders - have to read all of them and answer the
    // same thing on every tier.
    spec("feature-testing-examples/byte_buffer_representations.gos"),
    // A slice and a `Vec` share one runtime representation and are written
    // differently, so the spelling has to come from the static type on every
    // tier rather than from the value the formatter is handed.
    spec("feature-testing-examples/sequence_spelling.gos"),
    // In-place append fast paths: a tail-position `v.push(x)` inside an `if` /
    // `match` arm, `s += x` / `*out += x`, and the `&mut`-arg write-back cell
    // move (with its clone fallback when a sibling argument reads the same
    // local). These avoid the per-call copy that made build loops O(n^2) on
    // the VM; output must stay bit-identical across tiers.
    spec("feature-testing-examples/inplace_mut_append_parity.gos"),
    // Arithmetic operator overloading: `+ - * /` on a user struct route to its
    // `add`/`sub`/`mul`/`div` impl method; the result is the method's return
    // type (incl. a heterogeneous `Mul -> f64`). Bit-identical across tiers.
    spec("feature-testing-examples/operator_overload_arith.gos"),
    // Vector-math operator overloading: `Vec3` with `impl Add / Sub / Mul /
    // Neg / Index` drives `a + b`, `v * s`, `-v`, `v[i]`, and compound
    // assignment (`+=`, `*=`) through the same impls, inside a hot helper
    // loop so the JIT tier compiles it. Bit-identical across tiers.
    spec("feature-testing-examples/operator_overload_vec3.gos"),
    // Operator overloading on enums (`+`, unary `-`, `+=` on bound locals
    // and inline constructors) and on generic structs (`impl<T> Add for
    // Wrap<T>`), including a chained field read of the operator result
    // (`(a + b).v`) with an `f64` payload. Bit-identical across tiers.
    spec("feature-testing-examples/operator_overload_enum_generic.gos"),
    // Byte literals compare against the integer byte view without a cast
    // (`s.as_bytes()[i] == b'>'`); a byte literal is an `Int` value on
    // every tier.
    spec("feature-testing-examples/byte_literal_compare.gos"),
    spec("feature-testing-examples/byte_literal_match.gos"),
    spec("feature-testing-examples/narrow_int_width.gos"),
    // Negation, complement, shifts, and the wrapping methods answer at the
    // declared width of a narrow integer on every tier and in both profiles.
    spec("feature-testing-examples/narrow_int_unary_width.gos"),
    // An `else if` chain with no final `else`, and a loop body whose tail is
    // an `if` chain, discard their branch values the way a statement does.
    spec("feature-testing-examples/if_chain_discarded_value.gos"),
    spec("feature-testing-examples/nested_container_places.gos"),
    spec("feature-testing-examples/struct_field_reassign.gos"),
    spec("feature-testing-examples/trait_default_body.gos"),
    spec("feature-testing-examples/enum_payload_mut_dispatch.gos"),
    spec("feature-testing-examples/enum_self_rebind.gos"),
    spec("feature-testing-examples/enum_mut_receiver_places.gos"),
    spec("feature-testing-examples/static_mut_cells.gos"),
    spec("feature-testing-examples/string_place_mutators.gos"),
    spec("feature-testing-examples/serde_typed_entry_points.gos"),
    spec("feature-testing-examples/goroutine_shared_capture.gos"),
    // The two String index spaces stay distinct: `len`/`[]`/iteration count
    // Unicode scalars (`s[i]` is a `char`), while `byte_len`/`substring`/
    // `byte_at`/`as_bytes` take byte offsets and `byte_at` yields the byte
    // as an `i64`. Bit-identical across tiers.
    spec("feature-testing-examples/string_char_index_scan.gos"),
    // Move-on-last-use: draining a uniquely-owned consumable scrutinee in a
    // guard-free `match` must be suppressed for an arm whose refutable
    // sub-pattern (a literal) can fail after a field is emptied and fall
    // through to a later arm that re-reads the same variant. Also covers the
    // all-binding drain shape and the for-loop element drain over a rebuilt
    // recursive enum. Bit-identical across tiers.
    spec("feature-testing-examples/move_on_last_use_match.gos"),
    // `from_json` infers its type argument from the binding annotation, so the
    // turbofish is optional; the decode is identical on every tier.
    spec("feature-testing-examples/from_json_infer.gos"),
    // Auto-derived serde over Option / tuple / Vec / nested-struct fields.
    spec("feature-testing-examples/serde_more_field_kinds.gos"),
    spec("feature-testing-examples/serde_typed_reader.gos"),
    // Sequences of narrow integers and chars keep each element's sign and
    // range through construction, closures, search, order, and serde.
    spec("feature-testing-examples/vec_narrow_elements.gos"),
    // Map keys and values, set and array copies, collected iterators,
    // decoded documents, and arrays lent `&mut` all hold narrow elements
    // packed, and a lent array sees the callee's writes.
    spec("feature-testing-examples/vec_narrow_producers.gos"),
    // The inline Option/Result enum payload crosses fn boundaries as i128;
    // combined with wide shifts and comparisons this pins the i128 ABI and
    // instruction lowering bit-identically across tiers (the aarch64 backend
    // in particular, exercised on the native-arm and cross CI jobs).
    spec("feature-testing-examples/i128_enum_payload_arith.gos"),
    // Structural aggregate comparison: fixed-array / Vec `==`/`!=` and tuple
    // ordering (all six operators) are bit-identical across tiers (the VM
    // walks them at runtime; compiled routes to gos_rt_tuple_cmp / vec_eq).
    spec("feature-testing-examples/aggregate_compare.gos"),
    // Structs and enums compare and order by their fields whatever they
    // hold - newtypes, carriers, sequences, nested and mutually recursive
    // enums, type parameters - including a by-value enum bound by a `for`
    // loop and a newtype another module re-exports.
    spec("feature-testing-examples/structural_compare_fields.gos"),
    spec("feature-testing-examples/newtype_field_loop_eq.gos"),
    spec("feature-testing-examples/reexported_newtype_field_eq.gos"),
    // A struct read out of a sequence by index and answered by value owns
    // its fields, whether a method, a `let`, or a `static mut` hands it back.
    spec("feature-testing-examples/element_returned_by_value.gos"),
    // A derived `default()` fills newtype and tuple fields and is reached by
    // `Type::default()` inside the module that declares the type.
    spec("feature-testing-examples/derive_default_in_module.gos"),
    // A pattern names its enum through `super::`, `crate::`, or `self::`.
    spec("feature-testing-examples/qualified_pattern_paths.gos"),
    // `unicode::word_bounds` answers its segments as strings on every tier.
    spec("feature-testing-examples/unicode_word_bounds_segments.gos"),
    // `Key::S` stays a variant pattern beside a module's `const S`; a const
    // named in a pattern still matches by value.
    spec("feature-testing-examples/variant_named_like_a_const.gos"),
    spec("feature-testing-examples/prelude_variants_beside_user_variants.gos"),
    spec("feature-testing-examples/method_defaults_beside_same_named_methods.gos"),
    // A module's `static mut` is reached by its path beside a parameter
    // named like the module.
    spec("feature-testing-examples/module_static_beside_same_named_local.gos"),
    // Aggregates of scalars, strings, and handles cross a spawned call.
    spec("feature-testing-examples/spawn_aggregate_arguments.gos"),
    // A generic type's method taking `Fn(M) -> ..` accepts a named function.
    spec("feature-testing-examples/generic_method_takes_named_fn.gos"),
    // `sort_by_key` / `sort_by_key_desc` Vec methods with scalar and tuple
    // (multi-key) keys; the key body is inlined into a `sort_by` comparator
    // that orders with `<`, identical on every tier.
    spec("feature-testing-examples/sort_by_key.gos"),
    // Comptime: `comptime { ... }` blocks and `comptime fn` calls are
    // evaluated on the VM during compilation and spliced into the source as
    // literals, so every tier compiles the identical constant (scalar /
    // string / float / bool / char results, const initializers, nesting).
    spec("feature-testing-examples/comptime_fold.gos"),
    // Comptime reflection (`typeInfo::<T>()`) + codegen: a comptime fn
    // consumes the reflected fields to generate a string (SQL DDL, field
    // lists), folded to a literal identical on every tier.
    spec("feature-testing-examples/comptime_reflection.gos"),
    // Comptime parameters (`fn f(comptime n, ...)`) fold their argument at
    // the call site, and the `regex!` / `sql!` validation macros validate at
    // build time and fold to the validated string on every tier.
    spec("feature-testing-examples/comptime_params_validate.gos"),
    // Code-emitting comptime (`codegen(...)`): a comptime fn reflects a
    // type's fields and emits a native serializer body, spliced as raw
    // source, and a splice of any type (an integer expression). The emitted field code is identical on every tier and carries
    // no runtime reflection.
    spec("feature-testing-examples/comptime_codegen.gos"),
    // Phase 2 staged reflection: a `for` over `typeInfo::<T>()` is unrolled
    // per field in the single compile (no fold pass), `field_of` projects
    // the concrete field, and a `match` over the comptime field type folds
    // to the taken arm. Native field code, identical on every tier.
    spec("feature-testing-examples/comptime_inline_for.gos"),
    spec("feature-testing-examples/comptime_reflect_generic_paths.gos"),
    spec("feature-testing-examples/generic_default_through_param.gos"),
    spec("feature-testing-examples/drop_handle_lent_fields.gos"),
    spec("feature-testing-examples/deref_nested_field_offsets.gos"),
    spec("feature-testing-examples/drop_handle_scoped_copies.gos"),
    spec("feature-testing-examples/answered_binding_cleanups.gos"),
    spec("feature-testing-examples/drop_type_option_field_store.gos"),
    spec("feature-testing-examples/match_join_vec_owner.gos"),
    spec("feature-testing-examples/result_holder_payloads.gos"),
    spec("feature-testing-examples/method_arg_lending.gos"),
    spec("feature-testing-examples/carrier_scalar_equality.gos"),
    spec("feature-testing-examples/branch_shared_stores.gos"),
    spec("feature-testing-examples/match_payload_passed_on.gos"),
    spec("feature-testing-examples/answered_payload_owners.gos"),
    spec("feature-testing-examples/matched_node_cleanup_order.gos"),
    spec("feature-testing-examples/compiled_answers_shared_enums.gos"),
    spec("feature-testing-examples/wide_carrier_payloads.gos"),
    spec("feature-testing-examples/lent_struct_returned_parts.gos"),
    spec("feature-testing-examples/method_result_bindings.gos"),
    spec("feature-testing-examples/repeat_struct_vec_fields.gos"),
    spec("feature-testing-examples/shared_handle_field_stores.gos"),
    spec("feature-testing-examples/join_named_defaults_std_receiver.gos"),
    spec("feature-testing-examples/netip_normalize_result.gos"),
    spec("feature-testing-examples/http_request_field_push.gos"),
    spec("feature-testing-examples/std_wrapper_name_shadowed.gos"),
    spec("feature-testing-examples/typeinfo_generic_methods.gos"),
    spec("feature-testing-examples/http_gzip_bytes.gos"),
    spec("feature-testing-examples/let_chain_shared_else.gos"),
    spec("feature-testing-examples/http_server_listen_tls.gos"),
    spec("feature-testing-examples/match_field_cleanup.gos"),
    spec("feature-testing-examples/fn_item_branch_join.gos"),
    spec("feature-testing-examples/semaphore_weights.gos"),
    spec("feature-testing-examples/cohort_cancel_many_parked.gos"),
    spec("feature-testing-examples/runtime_guard_closures.gos"),
    spec("feature-testing-examples/drop_type_cycles.gos"),
    spec("feature-testing-examples/drop_handle_sync_fields.gos"),
    spec("feature-testing-examples/channel_option_drop_handles.gos"),
    spec("feature-testing-examples/sync_pool_per_worker.gos"),
    spec("feature-testing-examples/select_enum_payloads.gos"),
    spec("feature-testing-examples/frozen_method_receivers.gos"),
    spec("feature-testing-examples/assoc_field_box_layout.gos"),
    // A generic function that codes its type parameter through a typed serde
    // turbofish is specialised per call site, and one generic helper calls
    // another with its parameter: JSON, TOML, and YAML on every tier.
    spec("feature-testing-examples/comptime_generic_serde.gos"),
    // Transparent `type X = T` aliases: interchangeable with the underlying
    // type in lets, params, returns, struct fields, composites, and chains,
    // lowering identically on every tier (no opaque nominal alias).
    spec("feature-testing-examples/type_alias_transparent.gos"),
    // Tuple structs: construction, positional `.N` access, and destructuring
    // (let / match / fn params), modelled as named fields "0".."N-1".
    spec("feature-testing-examples/tuple_structs.gos"),
    // Every `for` loop source shape: literal, `enumerate` over a literal or
    // a binding, `iter().enumerate()`, and an `Iterator<T>` binding. Each
    // must yield its elements once rather than restarting at index zero.
    spec("feature-testing-examples/iterator_loop_sources.gos"),
    // Tuple surface: heterogeneous elements, chained `.N.M` reads through a
    // nested tuple, positional assignment, structural compare/sort, and
    // `{}` / `{:?}` of a nested tuple.
    spec("feature-testing-examples/tuple_surface.gos"),
    // Named struct construction: keyed, positional, and mixed brace literals
    // all lower to declaration-order fields on every tier.
    spec("feature-testing-examples/named_struct_brace_construction.gos"),
    // Structs / enums compare and order by value with no `#[derive(...)]`:
    // auto-synthesized `eq` / `cmp`, plus `..` rest in multi-field variants.
    spec("feature-testing-examples/structural_comparison.gos"),
    spec("feature-testing-examples/nested_function_items.gos"),
    spec("feature-testing-examples/nested_struct_items.gos"),
    // Operator overloading (`% - ! | & ^ << >> []`), the desugar macros
    // (`matches!` / `dbg!`), and `x.into()` routing to `B::from(x)`.
    spec("feature-testing-examples/operator_overloads.gos"),
    // A written `cmp` decides the order every sequence ordering site reads,
    // and a type with none keeps the field-by-field order through the same
    // path: sort, sort_stable, min / max, and the sorted-sequence searches.
    spec("feature-testing-examples/user_cmp_ordering.gos"),
    // `main` and a goroutine recurse past any fixed stack size: stacks grow
    // on demand to a memory-based limit on every tier.
    spec("feature-testing-examples/deep_recursion_grows.gos"),
    // A goroutine's short stack continues on a large one for every source of
    // depth: recursion, callbacks, a large frame, a nested value.
    spec("feature-testing-examples/goroutine_stack_continues.gos"),
    // A struct that holds its own type in a list compares and orders by
    // value.
    spec("feature-testing-examples/recursive_struct_equality.gos"),
    // `?` on an `Option` in a function whose own `Option` holds a larger
    // struct.
    spec("feature-testing-examples/try_none_in_a_wider_option.gos"),
    // What a `&mut` parameter writes, beside copies, other parameters, and a
    // closure that captures the same variable.
    spec("feature-testing-examples/mut_params_keep_their_values.gos"),
    // Recursion past the first stack with parameters the function never reads.
    spec("feature-testing-examples/deep_recursion_unread_params.gos"),
    // An enum stored by value that holds itself through a list and a map:
    // its equality and its traversal on every tier.
    spec("feature-testing-examples/enum_holding_itself_in_list_and_map.gos"),
    // `()` compares equal inside a `Result`, an `Option`, and a tuple.
    spec("feature-testing-examples/carrier_unit_equality.gos"),
    // Two ranges of lists compared with `==`, which reads both in place.
    spec("feature-testing-examples/range_equality_in_place.gos"),
    // A list, map, tuple, struct, or enum whose elements hold a map or a set
    // compares by its contents.
    spec("feature-testing-examples/container_equality.gos"),
    // The same in a program whose own names match the prelude's: an imported
    // `Map`, variants named `None` and `Some`.
    spec("feature-testing-examples/container_equality_beside_program_names.gos"),
    // Ordering is declared: a derived or written `cmp` orders a user type,
    // and equality stays structural.
    spec("feature-testing-examples/derived_order.gos"),
    // An enum orders by its own declaration where another enum, or the
    // prelude, has variants of the same names.
    spec("feature-testing-examples/enum_order_beside_shared_variant_names.gos"),
    // Pattern destructuring in function parameters (tuple / struct /
    // tuple-struct), bound via a fresh local + injected destructuring let.
    spec("feature-testing-examples/param_destructure.gos"),
    // Tuple-struct serde: position-keyed JSON object round-trip.
    spec("feature-testing-examples/tuple_struct_serde.gos"),
    // Phase 1 BTreeMap: String keys, i64 values, key-sorted iteration.
    spec("feature-testing-examples/btreemap_i64_keys.gos"),
    // Every hashable key shape - tuple, String-bearing tuple, struct, enum
    // (unit and payload), fixed array - keys by value on every tier, and
    // `keys()` rebuilds the aggregate the program wrote.
    spec("feature-testing-examples/hashable_map_keys.gos"),
    spec("feature-testing-examples/map_string_key_lengths.gos"),
    // `Map::from` / `BTreeMap::from` over a runtime sequence of pairs, the
    // tuple-returning `map` closure that feeds one, and the positional `let`
    // that takes a `split` result apart.
    spec("feature-testing-examples/map_from_sequence.gos"),
    // Traversal methods on `&Map` / `&Set` walk the collection the reference
    // names, matching the same call written on the collection itself.
    spec("feature-testing-examples/keyed_traversal_through_ref.gos"),
    // A map is equal to a map holding the same entries and a set to a set
    // holding the same members, whatever order they went in and whichever
    // representation each settled into; a value that stands for a whole value
    // compares by its content rather than by the word that reaches it.
    spec("feature-testing-examples/map_set_content_equality.gos"),
    // A byte walk is bounded by the string's UTF-8 length, not by its scalar
    // count, so a multi-byte string keeps its trailing bytes.
    spec("feature-testing-examples/string_byte_iteration.gos"),
    // `DynValue` is constructed and read back from pure Gossamer - by kind,
    // by runtime arm name, and by position - identically on every tier.
    spec("feature-testing-examples/dyn_value_surface.gos"),
    // An or-pattern binding one name from different payload positions reads
    // the field the alternative that matched supplies.
    spec("feature-testing-examples/or_pattern_payload_binding.gos"),
    // Trimming one edge of a string answers the same text everywhere.
    spec("feature-testing-examples/string_trim_edges.gos"),
    // A generic function and a generic method under a trait bound each
    // specialise per call site, free-standing and on a receiver alike.
    spec("feature-testing-examples/generic_trait_bound_method.gos"),
    // Mapping over an `Option` of a struct answers a value of the
    // closure's own type, whatever the receiver held.
    spec("feature-testing-examples/option_map_struct_field.gos"),
    // A `&mut Option<T>` reads and writes the carrier its caller holds, and
    // the payload outlives the frame that built it.
    spec("feature-testing-examples/mut_option_ref_writeback.gos"),
    // A fixed array's elements fill whole slots, so a `char`, a `bool`, or a
    // narrow integer reads back as the value it was written as.
    spec("feature-testing-examples/fixed_array_narrow_slots.gos"),
    // A map value that stands for a whole value - a sequence, an aggregate,
    // a float - compares by its content on every tier.
    spec("feature-testing-examples/map_set_aggregate_value_equality.gos"),
    // A sequence element pairing a scalar with a struct holds the struct's
    // words inline, so a destructured binding reads each part at its own slot
    // offset and borrows the element the sequence still owns.
    spec("feature-testing-examples/seq_pair_struct_elements.gos"),
    // A `u64` / `usize` reads as unsigned wherever a value directly holds one -
    // on its own, as a sequence element, an `Option` / `Result` arm, or a
    // struct field - so a value at or above `i64::MAX` renders as its own
    // decimal on every tier.
    spec("feature-testing-examples/unsigned_width_rendering.gos"),
    // A slot-backed container holds one word per element, and that word holds
    // whichever scalar the type names - each integer width, `f32` / `f64`,
    // `bool`, `char` - with a heap ordering by the element's own comparison.
    spec("feature-testing-examples/slot_container_element_types.gos"),
    // A `Deque` / `Queue` / `Stack` holds an element of any type, and a
    // `MaxHeap` / `MinHeap` any element the language orders - a `String`, a
    // tuple, a struct, an enum, a fixed array, a nested container, an
    // `Option` - rendered and ordered identically on every tier.
    spec("feature-testing-examples/slot_container_any_element.gos"),
    // A method call binds to the receiver's own type: a same-named method on
    // another type, a `&mut self` method elsewhere, and a free function of
    // that name are all beside the point. A container hands a heap value out
    // owned, so a map read stays live for its reader.
    spec("feature-testing-examples/method_dispatch_by_receiver_type.gos"),
    // A `&mut` borrow of a struct field writes through to its owner, a `Set`
    // answers emptiness from its own count, and a payload read on an arm that
    // did not run reaches for no node at all.
    spec("feature-testing-examples/enum_and_reference_dispatch.gos"),
    // A `Set` answers membership and set algebra and walks through `iter()`
    // in an order it promises nothing about; a `BTreeSet` reads sorted, and
    // both render sorted. Every tier reproduces the same walk.
    spec("feature-testing-examples/set_unordered_contract.gos"),
    // A type's identity is the module declaring it, so two modules may each
    // declare `Point` and `Tag` without their constructors, `{:?}`, `==`,
    // map keying, or serde symbols colliding.
    spec("feature-testing-examples/module_scoped_type_names.gos"),
    // VecDeque both-ends ops: push/pop/peek front and back.
    spec("feature-testing-examples/vecdeque_full.gos"),
    // A generic function's call result keeps its instantiated concrete type
    // when used inline (`println!("{}", id(s))`), selecting the right
    // formatter; the compiled tiers must match the VM across scalar / string
    // / float / struct results, multi-parameter generics, and recursion.
    spec("feature-testing-examples/generic_call_result.gos"),
    // Generic struct TYPES holding `T` by value and `impl<T>` methods on
    // them: per-instantiation field layout and method specialisation make
    // `Wrapper<Point>` / `Wrapper<i64>::get` bit-identical across tiers
    // (scalar / string / float / struct payloads, two type parameters,
    // nesting, and an array of generic structs).
    spec("feature-testing-examples/generic_struct_types.gos"),
    // A method on a bounded `impl<T: Trait>` block dispatching through its
    // type parameter, with the receiver reached through a field. The concrete
    // impl takes `&self`, so the specialised copy passes its address.
    spec("feature-testing-examples/generic_impl_bound_dispatch.gos"),
    // A variable-bound range loop must not advance the binding that supplied
    // its start, so re-entering it from an enclosing loop starts over.
    spec("feature-testing-examples/range_loop_bound_not_mutated.gos"),
    // A tagged-pointer enum reached through the combinator surface, through a
    // closure argument at a direct call site, and a generic struct whose field
    // offsets come from the per-instantiation layout rather than the declared
    // one. Each shape previously read a slot address as a handle.
    spec("feature-testing-examples/aggr_enum_vec_combinators.gos"),
    spec("feature-testing-examples/aggr_enum_closure_arg.gos"),
    spec("feature-testing-examples/aggr_generic_struct_layout.gos"),
    // Two bounds on one parameter, the same pair written as a `where`
    // clause, one clause constraining two parameters, and impl-level plus
    // method-level bounds side by side - every bound resolves its own
    // trait's methods.
    spec("feature-testing-examples/typing_multi_bound.gos"),
    // Product and nested-payload match coverage: a tuple scrutinee, a fixed
    // array with a rest pattern, a nested `Option<Result<..>>`, and a
    // struct-variant pattern binding named fields through a reference.
    spec("feature-testing-examples/typing_match_exhaustiveness.gos"),
    // An enum-variant payload (`Ok(..)` / `Some(..)`) whose struct has a
    // nested struct-typed field: reading `v.inner.field` after the match must
    // resolve the leaf against the inner struct's type on every tier, so the
    // compiled tiers walk the payload's flat slots instead of misrouting the
    // read to a dynamic JSON lookup (which the VM tolerated but native did not).
    spec("feature-testing-examples/nested_struct_variant_payload.gos"),
    // Perceus reuse: an owned local reassigned in a loop recycles its dropped
    // block in place on the compiled tiers (the VM does not). Reuse is
    // observationally transparent, so the result must match across tiers; the
    // RC-child variant exercises child release before recycle.
    spec("feature-testing-examples/perceus_reuse.gos"),
    // A HashMap that crosses the `go` boundary is marked shared at the spawn,
    // so its biased lock synchronizes the two goroutines' concurrent inserts:
    // the per-key totals are deterministic and identical on every tier (a
    // goroutine-local map takes the lock-free fast path instead).
    spec("feature-testing-examples/goroutine_shared_map.gos"),
    // Scalar source indexing panics on every tier rather than yielding zero
    // or silently dropping an invalid write; valid indexed access remains
    // observable before the failure.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/oob_index_scalar_panic.gos")
    },
    // The same contract after the accessing body is compiled natively: the
    // warm-up promotes it, so the failing access runs as machine code.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/oob_index_after_jit_promotion.gos")
    },
    // Loop-versioning bounds-check elision for affine `xs[base + counter]`
    // accesses: the in-range unchecked clone and the out-of-range checked
    // fallback both stay bit-identical across the three tiers.
    spec("feature-testing-examples/bce_loop_versioning.gos"),
    spec("feature-testing-examples/bce_affine_shapes.gos"),
    // Counted-loop and caller-proven bounds facts across calls, read through
    // the per-parameter effect summaries.
    spec("feature-testing-examples/bce_across_calls.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/bce_across_calls_shrink_panic.gos")
    },
    // Out-of-range read of an aggregate-element Vec panics identically on
    // every tier (was a compiled segfault / VM field-access error).
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/oob_index_aggregate_panic.gos")
    },
    // An out-of-range outer index through a struct field panics rather than
    // reading through the address an out-of-range lookup does not have.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/oob_nested_vec_field_panic.gos")
    },
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/oob_nested_scalar_rows_panic.gos")
    },
    // Vec insert/remove are invariant mutators in method and qualified forms:
    // invalid indices panic instead of clamping or silently no-oping.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/vec_method_oob_panic.gos")
    },
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/vec_method_remove_oob_panic.gos")
    },
    // `swap` is an indexed write, not a resize: an out-of-range index is a
    // bounds panic on every tier rather than the silent no-op it once was.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/vec_method_swap_oob_panic.gos")
    },
    // Integer divide-by-zero panics with GX0005 + exit 101 identically on
    // every tier (the SIGFPE-vs-clean-panic class had no 3-tier gate).
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/div_zero_panic.gos")
    },
    // A match that slips past exhaustiveness (nested int payloads) panics
    // cleanly and identically on the VM and the compiled backstop - was a
    // VM-returns-zero / compiled-returns-garbage divergence.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/non_exhaustive_match_panic.gos")
    },
    // A `[v; n]` whose `n * elem_bytes` overflows aborts with a clean
    // `capacity overflow` panic on every tier (was a heap-corruption OOB
    // write / SIGSEGV on the compiled tiers). "before" is flushed first.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/vec_capacity_overflow.gos")
    },
    // Out-of-range `HashMap.inc_at` window returns 0 and inserts nothing on
    // every tier (was an unbounded slice / OOB read on the compiled tier).
    spec("feature-testing-examples/map_inc_at_oob.gos"),
    // Unbounded recursion yields a clean stack-overflow diagnostic instead of
    // a raw SIGSEGV on every tier now that the AOT `@main` installs the guard.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/deep_recursion_stack_overflow.gos")
    },
    // A byte-range `substring` that clamps mid-codepoint stays valid UTF-8
    // via the same lossy repair the interpreter uses (was raw invalid bytes
    // feeding `from_utf8_unchecked` on the compiled tier).
    spec("feature-testing-examples/str_substring_utf8_boundary.gos"),
    // Win B stdlib differential-parity coverage: every function in these
    // module groups produces bit-identical output on the VM, Cranelift, and
    // LLVM tiers (the sweep that found and fixed the split/equal_fold/parse,
    // path/time, and crypto-coerce divergences).
    spec("feature-testing-examples/winb_text_strings.gos"),
    spec("feature-testing-examples/winb_text_strconv.gos"),
    spec("feature-testing-examples/winb_text_utf8.gos"),
    spec("feature-testing-examples/winb_text_unicode.gos"),
    spec("feature-testing-examples/winb_text_fmt.gos"),
    spec("feature-testing-examples/winb_data_crypto.gos"),
    spec("feature-testing-examples/winb_data_encoding.gos"),
    spec("feature-testing-examples/binary_u8_varint_encode.gos"),
    spec("feature-testing-examples/winb_data_math.gos"),
    spec("feature-testing-examples/winb_data_regex.gos"),
    spec("feature-testing-examples/winb_coll_vec.gos"),
    spec("feature-testing-examples/winb_coll_map.gos"),
    spec("feature-testing-examples/winb_coll_set.gos"),
    spec("feature-testing-examples/winb_coll_iter.gos"),
    spec("feature-testing-examples/winb_coll_optres.gos"),
    spec("feature-testing-examples/winb_sys_path.gos"),
    spec("feature-testing-examples/winb_sys_time.gos"),
    spec("feature-testing-examples/winb_sys_bytes.gos"),
    spec("feature-testing-examples/winb_sys_misc.gos"),
    // Win B integrator-fix coverage: segfaults (Vec<Struct>::new+push,
    // HashSet<i64>::insert, regex::find_all bound-iter), silent-wrong
    // (map contains, parse_u64, JSON integer precision), and dispatch gaps
    // (HashSet to_vec/iter/clear, Vec method insert/remove, BTreeMap keys).
    spec("feature-testing-examples/winb2_vec_new_struct.gos"),
    spec("feature-testing-examples/winb2_hashset_i64.gos"),
    spec("feature-testing-examples/hashset_struct_keys.gos"),
    spec("feature-testing-examples/winb2_regex_find_all_bound.gos"),
    spec("feature-testing-examples/winb2_map_contains.gos"),
    spec("feature-testing-examples/winb2_parse_u64.gos"),
    spec("feature-testing-examples/winb2_json_int_precision.gos"),
    spec("feature-testing-examples/winb2_hashset_to_vec.gos"),
    spec("feature-testing-examples/module_aggregate_slots.gos"),
    spec("feature-testing-examples/winb2_vec_insert_remove.gos"),
    spec("feature-testing-examples/winb2_btreemap_keys.gos"),
    // 0.18.0 smaller items: String::from identity, parse-error Display,
    // scalar fixed-array out-of-range lenient zero-value.
    spec("feature-testing-examples/winb2_smaller_items.gos"),
    // JIT widening coverage fixtures (inliner edge-dissolving,
    // aggregate-interior bodies, char-field enums, mixed-arity).
    spec("feature-testing-examples/jit_inline_chain.gos"),
    spec("feature-testing-examples/jit_aggregate_local.gos"),
    // A hot loop constructing, copying, mutating, and dropping an aggregate
    // with an RC (String) field each iteration: the JIT must memcpy the copy
    // into its own frame slot (a mutation of the copy must not alias the
    // source) and reuse that slot rather than leaking a heap block per round.
    spec("feature-testing-examples/jit_aggregate_drop.gos"),
    spec("feature-testing-examples/jit_inline_aggregate_return.gos"),
    // A JIT-promoted hot loop that returns a 3-tuple, a struct, a `[i64; 4]`
    // array, and a monomorphised generic method's struct by value. Each call
    // lowers through the generalised structural-return (sret) ABI: the caller
    // allocates one correctly-sized stack slot per call site and the callee
    // writes the aggregate through it, so the loop is RSS-flat with no leak and
    // the returned pointer never dangles. Bit-identical VM / Cranelift / LLVM.
    spec("feature-testing-examples/aggregate_return_sret.gos"),
    spec("feature-testing-examples/jit_inline_const_args.gos"),
    spec("feature-testing-examples/jit_enum_char_field.gos"),
    spec("feature-testing-examples/jit_inline_vec_ops.gos"),
    // Word-stride Vec<f64>/Vec<i64> element get/set lower to inline
    // load/store off the GosVec header on the compiled tiers; covers read,
    // write, nested Vec, scalar lenient OOB, and an aggregate element type.
    spec("feature-testing-examples/vec_f64_inline_index.gos"),
    spec("feature-testing-examples/vec_get_method.gos"),
    spec("feature-testing-examples/jit_mixed_arity6.gos"),
    spec("feature-testing-examples/jit_aggregate_param.gos"),
    // Bytecode VM user-function inliner - must stay bit-identical to the
    // MIR-tier inlining already present in the compiled tiers.
    spec("feature-testing-examples/inline_scalar_kernel.gos"),
    spec("feature-testing-examples/temporary_wrap.gos"),
    spec("feature-testing-examples/temporary_method_dispatch.gos"),
    spec("feature-testing-examples/vecdeque_element_typing.gos"),
    spec("feature-testing-examples/method_dispatch_collisions.gos"),
    spec("feature-testing-examples/fmt_struct_enum.gos"),
    spec("feature-testing-examples/fmt_tuple_map.gos"),
    spec("feature-testing-examples/string_concat_chain.gos"),
    // Irrefutable let-pattern destructuring (struct / tuple-struct / enum
    // variant / nested / or-pattern) and const generic array length.
    spec("feature-testing-examples/let_destructure_struct.gos"),
    // Tuple-destructuring assignment over bindings, fields, indices, tuple
    // positions, nested tuples, and `_`.
    spec("feature-testing-examples/destructuring_assignment.gos"),
    // A container built into an aggregate the callee returns: the frame that
    // made it releases its own reference.
    spec("feature-testing-examples/returned_aggregate_container_share.gos"),
    spec("feature-testing-examples/const_generic_array_len.gos"),
    spec("feature-testing-examples/container_display.gos"),
    spec("feature-testing-examples/container_reassign_loop.gos"),
    // Closure capturing an inline aggregate reads every field, and the heap
    // box survives an escaping closure.
    spec("feature-testing-examples/closure_capture_aggregate.gos"),
    // Let-chains, open-ended range patterns, fixed-array slice patterns,
    // bounds-safe String.byte_at, and in-place / flat numeric Vec growth.
    spec("feature-testing-examples/let_chains.gos"),
    // A std trait's method called by path dispatches as the method call.
    spec("feature-testing-examples/std_trait_method_path.gos"),
    // A free function of several type parameters codes and reflects each,
    // one copy per whole turbofish.
    spec("feature-testing-examples/serde_two_type_params.gos"),
    // `Result::unwrap_err` / `expect_err` answer the error, and panic on an
    // `Ok` naming its value.
    spec("feature-testing-examples/result_unwrap_err.gos"),
    Spec {
        allow_nonzero: true,
        stderr_contains: Some("called `Result::unwrap_err()` on an `Ok` value: 42"),
        ..spec("feature-testing-examples/result_unwrap_err_panic.gos")
    },
    Spec {
        args: &["expect"],
        allow_nonzero: true,
        stderr_contains: Some("wanted a failure: 42"),
        ..spec("feature-testing-examples/result_unwrap_err_panic.gos")
    },
    // An `if let` with no final `else` drops its block's value.
    spec("feature-testing-examples/if_let_valued_block.gos"),
    spec("feature-testing-examples/open_ended_ranges.gos"),
    spec("feature-testing-examples/slice_pattern_fixed_array.gos"),
    spec("feature-testing-examples/slice_pattern_short_values.gos"),
    spec("feature-testing-examples/map_value_kinds_by_key.gos"),
    spec("feature-testing-examples/map_scalar_key_walks.gos"),
    spec("feature-testing-examples/carrier_constructor_turbofish.gos"),
    spec("feature-testing-examples/carrier_of_borrowed_element.gos"),
    spec("feature-testing-examples/sql_driver_deep_ops.gos"),
    spec("feature-testing-examples/vec_extend_truncate_in_place.gos"),
    spec("feature-testing-examples/testing_checks_and_tally.gos"),
    spec("feature-testing-examples/map_tuple_payload_walk.gos"),
    spec("feature-testing-examples/http_handle_field_writes.gos"),
    spec("feature-testing-examples/sql_handle_in_enum_field.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/string_byte_at_oob.gos")
    },
    spec("feature-testing-examples/vec_inplace_growth.gos"),
    spec("feature-testing-examples/record_update.gos"),
    spec("feature-testing-examples/nested_struct_record_update.gos"),
    spec("feature-testing-examples/map_iter_destructure.gos"),
    spec("feature-testing-examples/trait_bounds.gos"),
    spec("feature-testing-examples/nested_field_access.gos"),
    spec("feature-testing-examples/deque_drain_scaling.gos"),
    spec("feature-testing-examples/nested_vec_place_index.gos"),
    spec("feature-testing-examples/heap_word_tuple_order.gos"),
    spec("feature-testing-examples/word_tuple_equality.gos"),
    spec("feature-testing-examples/inlined_aggregate_ref_param.gos"),
    spec("feature-testing-examples/unsigned_shift_compare_crc.gos"),
    spec("feature-testing-examples/push_substring_append.gos"),
    spec("feature-testing-examples/field_iteration_holder_calls.gos"),
    spec("feature-testing-examples/unsigned_high_bit_sources.gos"),
    spec("feature-testing-examples/slice_results_char_index.gos"),
    spec("feature-testing-examples/field_iteration_callee_shapes.gos"),
    spec("feature-testing-examples/static_values_across_threads.gos"),
    spec("feature-testing-examples/push_mixed_width_aggregates.gos"),
    spec("feature-testing-examples/map_table_values_owned.gos"),
    spec("feature-testing-examples/map_vec_values_copies.gos"),
    spec("feature-testing-examples/unsigned_word_float_casts.gos"),
    spec("feature-testing-examples/narrow_unary_wrap.gos"),
    spec("feature-testing-examples/float_remainder.gos"),
    spec("feature-testing-examples/range_pattern_limit_bounds.gos"),
    spec("feature-testing-examples/sync_handles_typed.gos"),
    spec("feature-testing-examples/flat_map_iterator_callbacks.gos"),
    spec("feature-testing-examples/runtime_handles_typed.gos"),
    Spec {
        stdin: b"alpha\nbeta\ngamma\n",
        ..spec("feature-testing-examples/bufio_scanner_next.gos")
    },
    spec("feature-testing-examples/or_insert_field_path_write.gos"),
    spec("feature-testing-examples/mut_pattern_bindings_own_value.gos"),
    spec("feature-testing-examples/mut_ref_payload_enum_param.gos"),
    spec("feature-testing-examples/container_elements_owned.gos"),
    spec("feature-testing-examples/wrapping_arithmetic_operators.gos"),
    spec("feature-testing-examples/const_generic_values.gos"),
    spec("feature-testing-examples/const_generic_struct.gos"),
    spec("feature-testing-examples/const_generic_layout.gos"),
    spec("feature-testing-examples/user_index_scalar_result.gos"),
    spec("feature-testing-examples/generic_method_fn_only_param.gos"),
    spec("feature-testing-examples/generic_fn_value_callback.gos"),
    spec("feature-testing-examples/generic_body_closure.gos"),
    spec("feature-testing-examples/generic_static_trait_item.gos"),
    // Sort, binary search, and min/max order sequence elements, and
    // aggregates holding one, lexicographically through their descriptor.
    spec("feature-testing-examples/sort_nested_sequences.gos"),
    // A u64 orders and renders unsigned at every depth, and a Vec renders
    // `#[..]` inside a set, a map key, and a prelude min/max result.
    spec("feature-testing-examples/unsigned_and_nested_rendering.gos"),
    spec("feature-testing-examples/open_range_take.gos"),
    spec("feature-testing-examples/generic_enum_float_payload.gos"),
    spec("feature-testing-examples/generic_assoc_fn_result_method.gos"),
    spec("feature-testing-examples/generic_channel_payload.gos"),
    // A fn item, a generic fn, or a capture-free closure stored in a Vec, a
    // fixed array, a struct field, a tuple, or an enum payload is the
    // env-shaped callable a call through that slot reads.
    spec("feature-testing-examples/callable_in_aggregate_slots.gos"),
    // The same callables stored as Map values, by literal and by insert.
    spec("feature-testing-examples/callable_in_map_values.gos"),
    spec("feature-testing-examples/pop_scalar_aggregate_into.gos"),
    spec("feature-testing-examples/json_encode_stream.gos"),
    spec("feature-testing-examples/json_encode_stream_shapes.gos"),
    spec("feature-testing-examples/regex_find_all_count.gos"),
    spec("feature-testing-examples/rc_elision.gos"),
    spec("feature-testing-examples/rc_guarded_walk_holder.gos"),
    spec("feature-testing-examples/rc_ref_receiver_copy_holder.gos"),
    spec("feature-testing-examples/bounds_check_elim.gos"),
    spec("feature-testing-examples/borrowed_option_result.gos"),
    spec("feature-testing-examples/aggregate_binding.gos"),
    // A `[rust-bindings]` call answers the same on every tier. The fixture is
    // a project, so each tier loads or links the binding its manifest names.
    spec("feature-testing-examples/binding_all_tiers/src/main.gos"),
    // Every wire shape a binding takes or answers, and callables a binding
    // keeps from one call and calls from a later one, alike on every tier.
    spec("feature-testing-examples/binding_wire_shapes/src/main.gos"),
    // Two bindings depending on one Rust crate share one copy of its state.
    spec("feature-testing-examples/binding_shared_state/src/main.gos"),
    // A type sharing its bare name with a sibling module's renders through
    // its own synthesized methods.
    spec("feature-testing-examples/same_named_types_render/src/main.gos"),
    // A value whose last use hands it to a new holder keeps its contents:
    // constructor fields, a dead copy, a pushed element view, and an aggregate
    // copy returned after its source field is set to null.
    spec("feature-testing-examples/uniqueness_handoffs.gos"),
    // The parallel adapters answer what their sequential twins answer, on
    // every tier, above and below the grain, and a reduction's float bits do
    // not depend on the tier.
    spec("feature-testing-examples/par_adapters.gos"),
    spec("feature-testing-examples/par_below_grain.gos"),
    spec("feature-testing-examples/par_reduce_determinism.gos"),
    // Order and equality read values rather than the storage they sit in.
    spec("feature-testing-examples/value_order_and_equality.gos"),
    spec("feature-testing-examples/fs_metadata.gos"),
    spec("feature-testing-examples/html_escape.gos"),
    spec("feature-testing-examples/html_template_render.gos"),
    spec("feature-testing-examples/crypto_ecdsa.gos"),
    spec("feature-testing-examples/sync_rwlock.gos"),
    spec("feature-testing-examples/context_cancel.gos"),
    spec("feature-testing-examples/metrics_observability.gos"),
    spec("feature-testing-examples/os_signal_subscribe.gos"),
    spec("feature-testing-examples/array_bounds_probe.gos"),
    spec("feature-testing-examples/array_literal_vec_methods.gos"),
    spec("feature-testing-examples/vec_aggregate_rc_ownership.gos"),
    // A by-value struct's `Vec` / `[T]` field: construction moves the vector in,
    // struct copy / `..base` share it (retained through the vec count), a field
    // extract borrows it, and every owner frees it once at death. Covers the
    // drop pass's Vec-field teardown plus the Cranelift single-slot-aggregate
    // and struct-update (`..base` projected operand) lowering.
    spec("feature-testing-examples/struct_vec_field.gos"),
    // A `&self` / `&mut self` method returning a heap field by value: the
    // caller's share is minted through the reference, so the receiver's own
    // buffer survives the caller's release and the next iteration's growth.
    spec("feature-testing-examples/field_return_through_ref.gos"),
    // A sequence or map whose element is wider than one slot walks through a
    // cursor that carries the element's address, so a chain runs per element
    // pulled and a terminal rebuilds storage of the element's own shape.
    spec("feature-testing-examples/lazy_iter_aggregate_elements.gos"),
    // Nested vectors: build `Vec<Vec<i64>>` by push and an `[[i64]]` literal,
    // double-index `a[i][j]`, iterate an inner row via the outer index, mutate
    // an inner element and grow an inner row, and drop the whole structure.
    spec("feature-testing-examples/nested_vec_ops.gos"),
    spec("feature-testing-examples/mut_ref_scalar_writeback.gos"),
    spec("feature-testing-examples/mut_ref_string_writeback.gos"),
    spec("feature-testing-examples/mutability_explicit_parity.gos"),
    spec("feature-testing-examples/fixed_array_mut_param_copy.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/byte_vec_i64_model.gos")
    },
    spec("feature-testing-examples/map_iteration_order.gos"),
    spec("feature-testing-examples/map_traversal_key_order.gos"),
    spec("feature-testing-examples/usize_compare.gos"),
    spec("feature-testing-examples/u64_unsigned.gos"),
    spec("feature-testing-examples/channel_close_drain.gos"),
    spec("feature-testing-examples/chan_struct_payload.gos"),
    spec("feature-testing-examples/chan_carrier_elements.gos"),
    spec("feature-testing-examples/doctest_fences.gos"),
    spec("feature-testing-examples/map_struct_field_semantics.gos"),
    spec("feature-testing-examples/map_field_in_vec_element.gos"),
    spec("feature-testing-examples/seq_methods_on_projected_receivers.gos"),
    spec("feature-testing-examples/float_bits_unsigned_args.gos"),
    spec("feature-testing-examples/channel_timers.gos"),
    Spec {
        nondeterministic: true,
        ..spec("feature-testing-examples/channel_fan_in.gos")
    },
    spec("feature-testing-examples/capture_by_reference.gos"),
    // A closure reads and writes the bindings it captures, whatever their
    // types; a spawned closure takes a snapshot of each at the spawn.
    spec("feature-testing-examples/closure_binding_capture.gos"),
    // A closure in a `while` condition is lifted like any other.
    spec("feature-testing-examples/while_condition_closures.gos"),
    // A spawned closure shares a binding nothing changes after the spawn
    // and snapshots one the spawning code still writes.
    spec("feature-testing-examples/spawn_shared_captures.gos"),
    // A `let` that neither side can write shares the value it names.
    spec("feature-testing-examples/immutable_let_shares.gos"),
    spec("feature-testing-examples/closure_capture_mutation.gos"),
    spec("feature-testing-examples/closure_lifetime_inference.gos"),
    spec("feature-testing-examples/closure_payload_typing.gos"),
    spec("feature-testing-examples/combinator_sweep.gos"),
    spec("feature-testing-examples/mut_ref_params.gos"),
    spec("feature-testing-examples/mut_ref_container_params.gos"),
    spec("feature-testing-examples/mut_ref_container_assign.gos"),
    spec("feature-testing-examples/http_surface.gos"),
    spec("feature-testing-examples/http_form_multipart.gos"),
    spec("feature-testing-examples/option_none_variant_collision.gos"),
    spec("feature-testing-examples/method_name_collision.gos"),
    spec("feature-testing-examples/drop_statement_temporaries.gos"),
    spec("feature-testing-examples/select_multiplex.gos"),
    spec("feature-testing-examples/select_closed_chan_ready.gos"),
    spec("feature-testing-examples/select_shared_token.gos"),
    spec("feature-testing-examples/map_block_value_drop_order.gos"),
    spec("feature-testing-examples/drop_struct_keys.gos"),
    spec("feature-testing-examples/http_request_partial_literal.gos"),
    spec("feature-testing-examples/moved_payload_children.gos"),
    spec("feature-testing-examples/select_ctx_cancel.gos"),
    spec("feature-testing-examples/let_else_binding.gos"),
    spec("feature-testing-examples/slice_param_coercion.gos"),
    spec("feature-testing-examples/enum_param_rc_repro.gos"),
    spec("feature-testing-examples/vec_param_aggregate_ctor.gos"),
    spec("feature-testing-examples/sort_struct_field_closure.gos"),
    spec("feature-testing-examples/sql_driverless.gos"),
    spec("feature-testing-examples/sql_ident_quoting.gos"),
    spec("feature-testing-examples/struct_copy_reclaim.gos"),
    spec("feature-testing-examples/struct_copy_followups.gos"),
    spec("feature-testing-examples/struct_container_reclaim.gos"),
    spec("feature-testing-examples/enum_unit_local.gos"),
    spec("feature-testing-examples/panic_hook.gos"),
    spec("feature-testing-examples/arena_blocks.gos"),
    spec("feature-testing-examples/arena_bump_objects.gos"),
    spec("feature-testing-examples/option_field_one_word.gos"),
    spec("feature-testing-examples/result_struct_payload.gos"),
    spec("feature-testing-examples/vec_literal_coercion.gos"),
    spec("feature-testing-examples/derive_traits.gos"),
    spec("feature-testing-examples/derive_struct_variant.gos"),
    spec("feature-testing-examples/struct_map_keys.gos"),
    spec("feature-testing-examples/atomic_bool.gos"),
    spec("feature-testing-examples/cycle_collector.gos"),
    spec("feature-testing-examples/cycle_reclaim.gos"),
    // The collector treats shared (escaped) objects as external live
    // edges while goroutines churn them: no trial-deletion through the
    // shared boundary, freed cycle nodes release their out-edges once.
    spec("feature-testing-examples/cycle_shared_goroutines.gos"),
    // A Vec-bearing enum payload survives escaping its constructing
    // frame (by-value call argument, returned through a second
    // boundary) and is reclaimed exactly once wherever the enum dies.
    spec("feature-testing-examples/enum_vec_payload_escape.gos"),
    spec("feature-testing-examples/jit_native_marshal.gos"),
    spec("feature-testing-examples/u8vec_scans.gos"),
    spec("feature-testing-examples/arena_regions.gos"),
    spec("feature-testing-examples/auto_regions.gos"),
    spec("feature-testing-examples/auto_regions_for.gos"),
    spec("feature-testing-examples/auto_regions_map_iter.gos"),
    spec("feature-testing-examples/auto_regions_closure_body.gos"),
    spec("feature-testing-examples/auto_regions_exits_calls.gos"),
    spec("feature-testing-examples/arena_held_handles.gos"),
    spec("feature-testing-examples/bool_vec_byte_stride.gos"),
    spec("feature-testing-examples/tuple_extract_region.gos"),
    spec("feature-testing-examples/defer_unwind_order.gos"),
    spec("feature-testing-examples/early_break_materializers.gos"),
    spec("feature-testing-examples/empty_vec_growth.gos"),
    spec("feature-testing-examples/vec_multislot_growth.gos"),
    spec("feature-testing-examples/doc_test_vs_unit_test_drift.gos"),
    spec("feature-testing-examples/error_chain_inspection.gos"),
    spec("feature-testing-examples/error_question_mark_propagation.gos"),
    spec("feature-testing-examples/float_cast_drift.gos"),
    spec("feature-testing-examples/format_precision_integers.gos"),
    spec("feature-testing-examples/format_precision_padding.gos"),
    spec("feature-testing-examples/format_spec.gos"),
    spec("feature-testing-examples/format_width_pad_parity.gos"),
    spec("feature-testing-examples/map_bare_iteration_binding.gos"),
    spec("feature-testing-examples/packed_enum_repr.gos"),
    spec("feature-testing-examples/contextual_keywords.gos"),
    spec("feature-testing-examples/carrier_return_tiers.gos"),
    spec("feature-testing-examples/closure_env_ownership.gos"),
    spec("feature-testing-examples/cohort_drain_deadline.gos"),
    spec("feature-testing-examples/cohort_enumeration.gos"),
    spec("feature-testing-examples/cohort_library_combinators.gos"),
    spec("feature-testing-examples/cohort_header_settings.gos"),
    spec("feature-testing-examples/slot_container_value_semantics.gos"),
    spec("feature-testing-examples/defer_exit_edges.gos"),
    spec("feature-testing-examples/format_spec_matrix.gos"),
    spec("feature-testing-examples/format_argument_forms.gos"),
    Spec {
        nondeterministic: true,
        skip_parity: Some("goroutines reach stdout in the order the scheduler runs them"),
        ..spec("feature-testing-examples/format_sinks_and_atomicity.gos")
    },
    spec("feature-testing-examples/binary_offset_accessors.gos"),
    spec("feature-testing-examples/float_bit_reinterpret.gos"),
    spec("feature-testing-examples/vec_bulk_and_binary_search.gos"),
    spec("feature-testing-examples/fs_error_text.gos"),
    spec("feature-testing-examples/fs_file_positional_io.gos"),
    spec("feature-testing-examples/fs_temp_file_lifecycle.gos"),
    spec("feature-testing-examples/fs_temp_resources.gos"),
    spec("feature-testing-examples/fs_dir_ops.gos"),
    spec("feature-testing-examples/fs_read_dir_names_only.gos"),
    spec("feature-testing-examples/fs_read_dir_metadata_read.gos"),
    spec("feature-testing-examples/stdlib_type_patterns_and_fields.gos"),
    spec("feature-testing-examples/for_over_free_call.gos"),
    spec("feature-testing-examples/fs_permission_modes.gos"),
    spec("feature-testing-examples/json_null_rendering.gos"),
    spec("feature-testing-examples/map_tuple_key_tuple_value.gos"),
    spec("feature-testing-examples/mut_param_is_a_copy.gos"),
    spec("feature-testing-examples/set_literal_rendering.gos"),
    spec("feature-testing-examples/vec_literal_rendering.gos"),
    spec("feature-testing-examples/container_in_aggregate_rendering.gos"),
    spec("feature-testing-examples/single_slot_aggregate_elements.gos"),
    spec("feature-testing-examples/generic_struct_callable_field.gos"),
    spec("feature-testing-examples/signal_wait_stop_and_cancel.gos"),
    spec("feature-testing-examples/process_run_inherit.gos"),
    spec("feature-testing-examples/sibling_field_call_arguments.gos"),
    spec("feature-testing-examples/process_run_in.gos"),
    spec("feature-testing-examples/path_split.gos"),
    spec("feature-testing-examples/path_value.gos"),
    // `os::hostname` reads the host name the same way on every tier.
    spec("feature-testing-examples/os_hostname.gos"),
    // `process::exit` runs the calling goroutine's pending defers first.
    spec("feature-testing-examples/process_exit_runs_defers.gos"),
    // `runtime::Guard` runs its cleanup once, at the end of the statement
    // that released its last reference; a binding holding one lives to the
    // end of its block.
    spec("feature-testing-examples/runtime_guard.gos"),
    // A type with `impl Drop` is a shared handle whose `drop` runs once, when
    // the last reference goes.
    spec("feature-testing-examples/drop_trait.gos"),
    // `fs::TempDir` / `fs::TempFile` remove themselves at their last release.
    spec("feature-testing-examples/fs_temp_paths.gos"),
    // `sync::Semaphore` caps concurrent holders through drop-type permits.
    spec("feature-testing-examples/sync_semaphore.gos"),
    // `time::Ticker` ticks without drift and stops at its last release.
    spec("feature-testing-examples/time_ticker.gos"),
    // Shell quoting, statistics, special functions, and `math::Complex`.
    spec("feature-testing-examples/numeric_helpers.gos"),
    // The `math::rand` helpers draw from an `Rng`'s own stream.
    spec("feature-testing-examples/rand_helpers.gos"),
    // A signed `MIN / -1` panics on every tier.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/int_div_overflow_panics.gos")
    },
    // Any integer type indexes; a wide index past `i64` panics naming it.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/any_integer_index.gos")
    },
    spec("feature-testing-examples/any_integer_index_nested.gos"),
    // A fieldless enum's vector stores each element at its declared width.
    spec("feature-testing-examples/fieldless_enum_vectors.gos"),
    // A sequence of strings, sequences, or structs keys a map by content.
    spec("feature-testing-examples/sequence_map_keys.gos"),
    // `&mut` to a narrow sequence element writes that element alone.
    spec("feature-testing-examples/narrow_element_mut_refs.gos"),
    // A tuple of scalars packs as the struct of the same fields does.
    spec("feature-testing-examples/packed_tuples.gos"),
    // Chunked transfer coding and Server-Sent Events blocks render the same
    // wire bytes on every tier, and a malformed chunked body decodes to "".
    spec("feature-testing-examples/http_chunked_codec.gos"),
    spec("feature-testing-examples/http_sse_events.gos"),
    // Each Stable module's items, and each fallible one's error path: bad
    // input to a decoder, a forged tag or signature, a missing file.
    spec("feature-testing-examples/stable_compress_contracts.gos"),
    spec("feature-testing-examples/stable_crypto_contracts.gos"),
    spec("feature-testing-examples/stable_encoding_contracts.gos"),
    spec("feature-testing-examples/stable_system_contracts.gos"),
    // A struct or tuple of scalars ending inside a word sits in a vector at
    // its own width, through every element operation and runtime-built
    // vector.
    spec("feature-testing-examples/packed_struct_vectors.gos"),
    // `json::encode` refuses a NaN or an infinity.
    spec("feature-testing-examples/json_non_finite_refused.gos"),
    spec("feature-testing-examples/duplicate_keys.gos"),
    spec("feature-testing-examples/time_civil_defaults.gos"),
    spec("feature-testing-examples/sort_stability.gos"),
    spec("feature-testing-examples/primitive_cmp.gos"),
    spec("feature-testing-examples/channel_end_reads.gos"),
    spec("feature-testing-examples/time_layouts.gos"),
    spec("feature-testing-examples/fs_links_copy_move.gos"),
    spec("feature-testing-examples/crypto_interop.gos"),
    spec("feature-testing-examples/net_dns_records.gos"),
    spec("feature-testing-examples/text_template.gos"),
    spec("feature-testing-examples/template_go_actions.gos"),
    spec("feature-testing-examples/template_object_value.gos"),
    spec("feature-testing-examples/template_block.gos"),
    spec("feature-testing-examples/multipart_binary_parts.gos"),
    spec("feature-testing-examples/serde_generic_struct_fields.gos"),
    spec("feature-testing-examples/enum_struct_payloads.gos"),
    spec("feature-testing-examples/mutex_cell_inline_updates.gos"),
    spec("feature-testing-examples/mutex_cell_shared_readers.gos"),
    spec("feature-testing-examples/collections_module_paths.gos"),
    spec("feature-testing-examples/json_decoder.gos"),
    spec("feature-testing-examples/fs_file_lock_exclusion.gos"),
    spec("feature-testing-examples/json_encode_nested_maps.gos"),
    spec("feature-testing-examples/crypto_keys.gos"),
    spec("feature-testing-examples/crypto_xwing.gos"),
    spec("feature-testing-examples/drop_type_map_index_write.gos"),
    spec("feature-testing-examples/drop_type_closure_capture_store.gos"),
    spec("feature-testing-examples/mutex_unlock_other_goroutine.gos"),
    // A compiled function and the VM share one lock: a wait, a refused
    // unlock, and a deadlock each run in compiled code under the JIT.
    Spec {
        allow_nonzero: true,
        stderr_contains: Some(
            "all goroutines are asleep - deadlock! (Mutex::lock can never complete)",
        ),
        ..spec("feature-testing-examples/mutex_shared_with_compiled_code.gos")
    },
    spec("feature-testing-examples/fs_file_binding_scope.gos"),
    spec("feature-testing-examples/mail_address_serde.gos"),
    spec("feature-testing-examples/template_unknown_function.gos"),
    spec("feature-testing-examples/drop_type_assoc_fn_result_binding.gos"),
    spec("feature-testing-examples/sql_pool_returns_on_drop.gos"),
    spec("feature-testing-examples/sql_native_driver_many_handles.gos"),
    spec("feature-testing-examples/drop_type_result_payload_per_iteration.gos"),
    spec("feature-testing-examples/drop_type_hand_offs.gos"),
    spec("feature-testing-examples/struct_literal_from_self.gos"),
    spec("feature-testing-examples/by_value_copy_field_kinds.gos"),
    spec("feature-testing-examples/map_copy_shares_table.gos"),
    spec("feature-testing-examples/element_reads_share.gos"),
    spec("feature-testing-examples/element_of_vector_copy_kept.gos"),
    spec("feature-testing-examples/http_middleware_chain_values.gos"),
    spec("feature-testing-examples/default_arg_struct_defaults.gos"),
    // `json::set` through a `&mut json::Value` writes the document it names.
    spec("feature-testing-examples/json_set_through_reference.gos"),
    // JSON values read from lists, defaulted, and rebuilt give one result on
    // every tier, and each value is freed once.
    spec("feature-testing-examples/json_values_kept_and_freed.gos"),
    spec("feature-testing-examples/json_values_in_containers.gos"),
    spec("feature-testing-examples/channel_values_kept_and_freed.gos"),
    spec("feature-testing-examples/goroutine_results_of_every_shape.gos"),
    spec("feature-testing-examples/iterators_used_on_one_path.gos"),
    spec("feature-testing-examples/weak_upgrades_kept.gos"),
    spec("feature-testing-examples/wide_and_nested_option_payloads.gos"),
    spec("feature-testing-examples/packed_struct_keys_and_walks.gos"),
    spec("feature-testing-examples/bit_counts_and_lane_masks.gos"),
    spec("feature-testing-examples/struct_options_unwrapped.gos"),
    spec("feature-testing-examples/values_replaced_while_read.gos"),
    spec("feature-testing-examples/functions_in_mutable_bindings.gos"),
    spec("feature-testing-examples/options_inside_options.gos"),
    spec("feature-testing-examples/values_freed_after_a_panic.gos"),
    spec("feature-testing-examples/values_freed_when_unwrap_panics.gos"),
    spec("feature-testing-examples/arguments_read_in_order.gos"),
    spec("feature-testing-examples/assignments_run_in_order.gos"),
    spec("feature-testing-examples/loops_over_fields_and_results.gos"),
    spec("feature-testing-examples/own_order_in_containers.gos"),
    spec("feature-testing-examples/own_order_in_keys.gos"),
    spec("feature-testing-examples/own_equality_in_searches.gos"),
    spec("feature-testing-examples/generic_types_as_keys.gos"),
    spec("feature-testing-examples/const_parameters_in_methods.gos"),
    spec("feature-testing-examples/own_order_with_const_parameters.gos"),
    spec("feature-testing-examples/derives_with_const_parameters.gos"),
    spec("feature-testing-examples/operators_with_const_parameters.gos"),
    spec("feature-testing-examples/newtype_operators.gos"),
    spec("feature-testing-examples/floats_compared_in_sequences.gos"),
    spec("feature-testing-examples/enums_in_ordered_keys.gos"),
    spec("feature-testing-examples/enums_as_map_keys.gos"),
    spec("feature-testing-examples/loops_over_enum_sets.gos"),
    spec("feature-testing-examples/generic_enum_payloads.gos"),
    spec("feature-testing-examples/two_word_enum_payloads.gos"),
    spec("feature-testing-examples/generic_enum_instances_freed.gos"),
    spec("feature-testing-examples/self_stored_and_captured.gos"),
    spec("feature-testing-examples/carrier_of_mutex_cell_get.gos"),
    spec("feature-testing-examples/frozen_values.gos"),
    spec("feature-testing-examples/frozen_for_loops.gos"),
    spec("feature-testing-examples/frozen_and_drop_params_jit.gos"),
    spec("feature-testing-examples/frozen_indexing.gos"),
    spec("feature-testing-examples/mut_carrier_payload_bindings.gos"),
    spec("feature-testing-examples/closure_question_mark_conversion.gos"),
    spec("feature-testing-examples/enums_sharing_variant_names.gos"),
    spec("feature-testing-examples/scrutinee_payload_outlives_removal.gos"),
    spec("feature-testing-examples/trait_default_assoc_same_name_types.gos"),
    spec("feature-testing-examples/json_value_through_mut_ref.gos"),
    spec("feature-testing-examples/handle_values_in_collections.gos"),
    spec("feature-testing-examples/cow_fresh_vector_sharing_paths.gos"),
    spec("feature-testing-examples/map_byte_values.gos"),
    spec("feature-testing-examples/crypto_x509_keys.gos"),
    spec("feature-testing-examples/netip_prefix.gos"),
    spec("feature-testing-examples/mut_whole_struct_arguments.gos"),
    spec("feature-testing-examples/math_rational.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/ordered_type_min_max.gos")
    },
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/int128_cast_bounds.gos")
    },
    spec("feature-testing-examples/http_request_literal.gos"),
    // An `http::Response` literal and its fields read the same wherever they are written.
    spec("feature-testing-examples/http_response_literals.gos"),
    spec("feature-testing-examples/program_types_named_like_std_handles.gos"),
    spec("feature-testing-examples/std_handles_beside_program_types.gos"),
    spec("feature-testing-examples/net_mail_address.gos"),
    spec("feature-testing-examples/drop_handle_goroutines.gos"),
    spec("feature-testing-examples/closure_sees_mut_ref_writes.gos"),
    // Writes through the fields of an `impl Drop` type edit the field in
    // place, and the shapes they lower to agree across tiers.
    spec("feature-testing-examples/drop_field_writes.gos"),
    spec("feature-testing-examples/image_gif_resize.gos"),
    spec("feature-testing-examples/wide_integers.gos"),
    spec("feature-testing-examples/string_parse_widths.gos"),
    spec("feature-testing-examples/copies_of_unwritten_values.gos"),
    spec("feature-testing-examples/list_edits_through_mut_ref.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/generic_arith_width.gos")
    },
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/process_exec.gos")
    },
    Spec {
        stdin: "hunter2 \u{00e9}t\u{00e9}\r\nsecond line\n".as_bytes(),
        ..spec("feature-testing-examples/term_read_password.gos")
    },
    // Indexing past a String's end names a string in its panic.
    spec("feature-testing-examples/string_index_oob_message.gos"),
    spec("feature-testing-examples/base32_decode.gos"),
    spec("feature-testing-examples/codec_validation.gos"),
    spec("feature-testing-examples/weak_references_in_containers.gos"),
    spec("feature-testing-examples/compress_archive_limits.gos"),
    spec("feature-testing-examples/lent_carrier_payloads.gos"),
    spec("feature-testing-examples/carrier_wrapped_parameters.gos"),
    spec("feature-testing-examples/match_tested_payloads.gos"),
    spec("feature-testing-examples/returned_tables.gos"),
    spec("feature-testing-examples/table_value_semantics.gos"),
    spec("feature-testing-examples/string_position_units.gos"),
    spec("feature-testing-examples/json_yaml_encode.gos"),
    spec("feature-testing-examples/bounded_channel.gos"),
    spec("feature-testing-examples/generic_function_monomorphization.gos"),
    spec("feature-testing-examples/generic_fn_param.gos"),
    spec("feature-testing-examples/named_function_item_coercion.gos"),
    spec("feature-testing-examples/goroutine_panic_isolation.gos"),
    Spec {
        nondeterministic: true,
        ..spec("feature-testing-examples/hashmap_counter_race.gos")
    },
    spec("feature-testing-examples/hashset_algebra.gos"),
    spec("feature-testing-examples/http2_push.gos"),
    spec("feature-testing-examples/http2_trailers.gos"),
    spec("feature-testing-examples/http_cookie.gos"),
    spec("feature-testing-examples/http_form_urlencoded.gos"),
    spec("feature-testing-examples/httptest_static_server.gos"),
    spec("examples/http_diagnostics_transport.gos"),
    spec("feature-testing-examples/http_router_lookup.gos"),
    spec("feature-testing-examples/http_serve_err_binding.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/integer_overflow_edges.gos")
    },
    spec("feature-testing-examples/intcode_day2_mut_slice_native.gos"),
    spec("feature-testing-examples/intcode_day2_native.gos"),
    spec("feature-testing-examples/iter_combinator_chain.gos"),
    spec("feature-testing-examples/iter_extra.gos"),
    spec("feature-testing-examples/sync_extra.gos"),
    spec("feature-testing-examples/math_rand.gos"),
    spec("feature-testing-examples/bytes_builder.gos"),
    spec("feature-testing-examples/net_ip.gos"),
    spec("feature-testing-examples/net_tcp_echo.gos"),
    spec("feature-testing-examples/net_tcp_read_deadline.gos"),
    spec("feature-testing-examples/net_read_into.gos"),
    spec("feature-testing-examples/string_push_utf8.gos"),
    spec("feature-testing-examples/aggr_map_field_return.gos"),
    spec("feature-testing-examples/aggr_by_value_param_storage.gos"),
    spec("feature-testing-examples/aggr_element_by_value_args.gos"),
    spec("feature-testing-examples/aggr_map_field_value_semantics.gos"),
    spec("feature-testing-examples/aggr_container_field_value_semantics.gos"),
    spec("feature-testing-examples/vec_container_field_elements.gos"),
    Spec {
        // Unix-domain sockets are POSIX-only; on Windows every entry
        // point returns an Err, so the program prints a bind-failure
        // message whose format differs between VM and native.
        skip_all: if cfg!(windows) {
            Some("Unix-domain sockets are not available on Windows")
        } else {
            None
        },
        ..spec("feature-testing-examples/net_unix_echo.gos")
    },
    spec("feature-testing-examples/vec_remove_inplace.gos"),
    spec("feature-testing-examples/map_value_heap_children.gos"),
    spec("feature-testing-examples/map_pop_then_drop.gos"),
    spec("feature-testing-examples/rc_move_elision.gos"),
    spec("feature-testing-examples/map_struct_value_access.gos"),
    spec("feature-testing-examples/map_iter_wildcard_destructure.gos"),
    spec("feature-testing-examples/mut_self_method_dispatch.gos"),
    spec("feature-testing-examples/single_field_struct_aggregate.gos"),
    spec("feature-testing-examples/struct_tuple_map_key.gos"),
    spec("feature-testing-examples/struct_keyed_map_value_iter.gos"),
    spec("feature-testing-examples/debug_option_result.gos"),
    spec("feature-testing-examples/debugfmt_floats.gos"),
    spec("feature-testing-examples/debugfmt_aggregates.gos"),
    spec("feature-testing-examples/debugfmt_nested_floats.gos"),
    spec("feature-testing-examples/goroutine_panic_join.gos"),
    spec("feature-testing-examples/chan_struct_local_recv.gos"),
    spec("feature-testing-examples/chan_select_struct_payload.gos"),
    spec("feature-testing-examples/net_tls_client.gos"),
    spec("feature-testing-examples/net_tls_client_modes.gos"),
    spec("feature-testing-examples/json_round_trip_fuzz.gos"),
    spec("feature-testing-examples/json_set_update.gos"),
    spec("feature-testing-examples/json_value_constructors.gos"),
    spec("feature-testing-examples/option_result_chain_methods.gos"),
    spec("feature-testing-examples/process_command.gos"),
    spec("feature-testing-examples/process_spawn_piped.gos"),
    spec("feature-testing-examples/method_dispatch_collision.gos"),
    spec("feature-testing-examples/module_qualified_enum_ctor.gos"),
    spec("feature-testing-examples/module_same_fn_names.gos"),
    // A program module named like a standard-library module keeps its own
    // functions: `json::render`, `fs::read`, and `iter::map` reach what the
    // program declared.
    spec("feature-testing-examples/user_module_shadows_std_names.gos"),
    // A path through a module imported with `crate::`, `self::`, or `super::`
    // reaches the item that module declares.
    spec("feature-testing-examples/crate_import_module_paths/src/main.gos"),
    // A reflecting generic specializes on its caller's type from a sibling
    // module, a nested module, and a dependency package, and same-named types
    // in two modules reflect their own fields.
    spec("feature-testing-examples/reflect_across_packages/src/main.gos"),
    // A value sent on a channel is the receiver's own: the sender's later
    // writes never reach it, whatever storage it carries.
    spec("feature-testing-examples/chan_send_value_semantics.gos"),
    // A goroutine captures an aggregate holding growable storage as a value
    // of its own, as a parallel callback and a spawned call's argument do.
    spec("feature-testing-examples/spawn_aggregate_captures.gos"),
    // Values passed through tuples, `Result`s, enum payloads, and rebound
    // bindings keep their contents, and every holder gives back its share.
    spec("feature-testing-examples/tuple_vec_of_aggregates_drop.gos"),
    // A parameter buffer handed to a standard-library reader answers the same
    // on every tier without being copied first.
    spec("feature-testing-examples/std_calls_borrow_param_buffers.gos"),
    // Every numeric primitive's limit constants, typed as the primitive.
    spec("feature-testing-examples/numeric_limit_constants.gos"),
    // A register reused by a later binding does not carry the earlier
    // binding's unsigned reading.
    spec("feature-testing-examples/uint_tag_register_reuse.gos"),
    // `Instant` and `Duration` count nanoseconds, with the Rust-shaped API.
    spec("feature-testing-examples/time_instant_nanos.gos"),
    spec("feature-testing-examples/time_duration_api.gos"),
    // Every map key kind holds every value kind, struct values included.
    spec("feature-testing-examples/map_aggregate_values_by_key_kind.gos"),
    // Float keys order by value in IEEE total order on every tier.
    spec("feature-testing-examples/btreemap_float_keys.gos"),
    // A nested `String` renders quoted, and `{:?}` quotes one at the top.
    spec("feature-testing-examples/debug_string_quoting.gos"),
    // A positional read reuses the caller's buffer, short at end of file.
    spec("feature-testing-examples/fs_read_at_into.gos"),
    // Goroutines in one cohort read one file positionally, overlapping.
    spec("feature-testing-examples/fs_positional_io_goroutines.gos"),
    // A `BTreeMap`'s ranges and first / last entries over every key kind.
    spec("feature-testing-examples/btreemap_range_api.gos"),
    // A `BTreeMap` built from a literal or `from` is ordered from its first entry.
    spec("feature-testing-examples/btreemap_literals.gos"),
    spec("feature-testing-examples/btreeset_range_api.gos"),
    // An unsigned integer renders its magnitude wherever it becomes text.
    spec("feature-testing-examples/unsigned_to_string.gos"),
    // A key or element type's own `cmp` seats every entry of an ordered
    // container.
    spec("feature-testing-examples/user_ordered_keys.gos"),
    // Goroutines fill `BTreeMap`s and send them to be merged.
    spec("feature-testing-examples/btreemap_goroutine_shared.gos"),
    // A map sent through a channel is the receiver's own table.
    spec("feature-testing-examples/map_channel_ownership.gos"),
    // A map answered inside a carrier is the caller's own table.
    spec("feature-testing-examples/map_in_carrier_ownership.gos"),
    // `zip` answers an iterator every consumer can advance.
    spec("feature-testing-examples/iter_zip_advances.gos"),
    spec("feature-testing-examples/mutex_poison_recovery.gos"),
    spec("feature-testing-examples/mutex_vs_channel_counter.gos"),
    // A `let`-bound guard releases its lock at every exit of its block.
    spec("feature-testing-examples/mutex_guard_scope.gos"),
    // A lock released while a panic unwinds is poisoned for later lockers.
    spec("feature-testing-examples/mutex_poison.gos"),
    spec("feature-testing-examples/numeric_conversion_matrix.gos"),
    spec("feature-testing-examples/option_default.gos"),
    spec("feature-testing-examples/option_unwrap_chain.gos"),
    spec("feature-testing-examples/result_default.gos"),
    spec("feature-testing-examples/try_option_propagation.gos"),
    spec("feature-testing-examples/try_err_conversion.gos"),
    spec("feature-testing-examples/crypto_sha_hex.gos"),
    spec("feature-testing-examples/os_signal_handler.gos"),
    spec("feature-testing-examples/panic_recover_round_trip.gos"),
    spec("feature-testing-examples/enum_clone_share.gos"),
    spec("feature-testing-examples/format_mutually_recursive_types.gos"),
    spec("feature-testing-examples/match_guard_payload.gos"),
    spec("feature-testing-examples/match_struct_payload_slot.gos"),
    spec("feature-testing-examples/pattern_match_exhaustiveness.gos"),
    spec("feature-testing-examples/pipe_operator_precedence.gos"),
    spec("feature-testing-examples/pipe_closure_step.gos"),
    Spec {
        // The example exercises `exec::run` against `echo`, `printf`,
        // `sh`, `true`, `false` - all Unix-only standalone executables
        // (on Windows `echo`/`true`/`false` are `cmd` builtins, not
        // resolvable via `Command::new`, and `sh`/`printf` aren't
        // present at all). Cross-platform shape would defeat the
        // demo's purpose. Linux + macOS cover the surface.
        skip_all: if cfg!(windows) {
            Some("uses Unix-only commands (echo, sh, printf, true, false)")
        } else {
            None
        },
        ..spec("feature-testing-examples/process_spawn_pipe.gos")
    },
    spec("feature-testing-examples/rc_release_drops.gos"),
    spec("feature-testing-examples/map_insert_borrowed_key_rc.gos"),
    spec("feature-testing-examples/map_index_parameter_key_rc.gos"),
    spec("feature-testing-examples/map_enum_value_replacement.gos"),
    spec("feature-testing-examples/module_scoped_structural_derives.gos"),
    spec("feature-testing-examples/static_shared_atomic_handles.gos"),
    spec("feature-testing-examples/static_aggregate_storage.gos"),
    spec("feature-testing-examples/static_aggregate_carrier_storage.gos"),
    spec("feature-testing-examples/static_carrier_aggregate_payload.gos"),
    spec("feature-testing-examples/fd_descriptor_user_impl.gos"),
    spec("feature-testing-examples/fd_raw_descriptors.gos"),
    spec("feature-testing-examples/fs_temp_dir_parent.gos"),
    spec("feature-testing-examples/process_look_path.gos"),
    spec("feature-testing-examples/jit_scalar_static_shared_cell.gos"),
    spec("feature-testing-examples/jit_static_accessor_callers.gos"),
    spec("feature-testing-examples/sort_by_key_callable_keys.gos"),
    spec("feature-testing-examples/newtype_fields_in_variant_payloads.gos"),
    spec("feature-testing-examples/read_only_bindings_share_storage.gos"),
    spec("feature-testing-examples/jit_unit_enum_fields.gos"),
    spec("feature-testing-examples/static_place_writes.gos"),
    spec("feature-testing-examples/static_vec_element_outlives_callee_write.gos"),
    spec("feature-testing-examples/aggregate_element_streams.gos"),
    spec("feature-testing-examples/shared_literal_storage.gos"),
    spec("feature-testing-examples/carrier_map_payload_shares.gos"),
    spec("feature-testing-examples/map_literal_string_entries.gos"),
    spec("feature-testing-examples/enum_one_word_struct_payload.gos"),
    spec("feature-testing-examples/callable_payloads_from_fn_items.gos"),
    spec("feature-testing-examples/variant_named_like_module_item.gos"),
    spec("feature-testing-examples/jit_enum_struct_variant_fields.gos"),
    spec("feature-testing-examples/jit_struct_valued_maps.gos"),
    spec("feature-testing-examples/jit_json_aggregate_locals.gos"),
    spec("feature-testing-examples/struct_patterns_in_modules.gos"),
    spec("feature-testing-examples/jit_struct_nested_and_atomic_fields.gos"),
    spec("feature-testing-examples/jit_generic_struct_shapes.gos"),
    spec("feature-testing-examples/closure_one_word_struct_capture.gos"),
    spec("feature-testing-examples/closure_written_vec_returned.gos"),
    spec("feature-testing-examples/lent_element_to_capturing_callee.gos"),
    spec("feature-testing-examples/xml_internal_entities.gos"),
    spec("feature-testing-examples/closure_captured_handles_escape.gos"),
    spec("feature-testing-examples/jit_enum_struct_payloads.gos"),
    spec("feature-testing-examples/jit_struct_boundary_shapes.gos"),
    spec("feature-testing-examples/jit_nested_packed_struct_fields.gos"),
    spec("feature-testing-examples/static_vec_pop.gos"),
    // A `Result` holding a `Result` of a struct with heap fields keeps them.
    spec("feature-testing-examples/nested_result_struct_payload.gos"),
    spec("feature-testing-examples/jit_byte_fields_and_unit_enums.gos"),
    spec("feature-testing-examples/static_values_answered.gos"),
    spec("feature-testing-examples/shared_exit_releases.gos"),
    spec("feature-testing-examples/select_send_values.gos"),
    spec("feature-testing-examples/serde_numeric_vector_fields.gos"),
    spec("feature-testing-examples/anchored_paths_skip_local_names.gos"),
    spec("feature-testing-examples/nearer_import_over_enclosing_item.gos"),
    spec("feature-testing-examples/option_methods_and_std_pipes.gos"),
    spec("feature-testing-examples/std_type_beside_same_named_user_type.gos"),
    spec("feature-testing-examples/container_assignment_copies.gos"),
    spec("feature-testing-examples/enum_json_encode_tagged.gos"),
    spec("feature-testing-examples/send_completes_before_close.gos"),
    spec("feature-testing-examples/assoc_fn_closure_param_types.gos"),
    spec("feature-testing-examples/stdlib_struct_rendering.gos"),
    spec("feature-testing-examples/aggregate_field_share_transfer.gos"),
    spec("feature-testing-examples/heap_enum_vector_field_return.gos"),
    spec("feature-testing-examples/heap_enum_container_payload_copy.gos"),
    spec("feature-testing-examples/map_tuple_payload_repeated_lookup.gos"),
    spec("feature-testing-examples/native_owner_lifecycles.gos"),
    spec("feature-testing-examples/method_vector_return_cleanup.gos"),
    spec("feature-testing-examples/rebound_string_field_transfer.gos"),
    spec("feature-testing-examples/carrier_unordered_payload_equality.gos"),
    spec("feature-testing-examples/module_scoped_auto_derives.gos"),
    spec("feature-testing-examples/map_owned_struct_value_rc.gos"),
    spec("feature-testing-examples/mut_string_return.gos"),
    spec("feature-testing-examples/string_accumulator_return.gos"),
    spec("feature-testing-examples/weak_refs.gos"),
    // `w.upgrade()` hands out an owned strong reference pinned in a
    // frame-owned shadow local: repeated / rebound / discarded upgrades
    // keep the accounting balanced on every tier.
    spec("feature-testing-examples/weak_upgrade_ownership.gos"),
    // `x.downgrade()` on a by-value aggregate: the referent lives in an RC
    // cell pinned by the creating scope, so liveness never depends on the
    // source binding's last read on any tier.
    spec("feature-testing-examples/weak_value_referent.gos"),
    // A `Weak` into a member of the classic reference-cycle shape: aggregate
    // stores copy and `downgrade()` pins its referent for the enclosing
    // scope, so `upgrade()` never observes when the collector ran.
    spec("feature-testing-examples/weak_into_strong_cycle.gos"),
    // Trees of `Option<Struct>` children torn down repeatedly: a plain tree,
    // nodes that also own a `String`, a subtree two parents share, and a
    // `Weak` into a node.
    spec("feature-testing-examples/rc_tree_teardown.gos"),
    // A Gossamer `String` carries a byte length and may hold interior NULs;
    // every compiled-tier shim must read it through that length rather than
    // scanning for a terminator.
    spec("feature-testing-examples/nul_in_strings.gos"),
    spec("feature-testing-examples/recursive_enum_walk.gos"),
    spec("feature-testing-examples/heap_enum_by_value_param.gos"),
    // Structural `==` / `!=` on heap (recursive / Box / Vec-bearing) enums:
    // equal-but-distinct allocations compare true on every tier.
    spec("feature-testing-examples/enum_struct_eq.gos"),
    spec("feature-testing-examples/reference_alias_mutation.gos"),
    spec("feature-testing-examples/regex_unicode_categories.gos"),
    spec("feature-testing-examples/regex_count.gos"),
    Spec {
        skip_parity: Some("poll-attempt count is scheduler-dependent; output varies across tiers"),
        ..spec("feature-testing-examples/select_default_timing.gos")
    },
    spec("feature-testing-examples/slice_methods.gos"),
    spec("feature-testing-examples/slice_subslicing.gos"),
    spec("feature-testing-examples/sort_by_comparator_reach.gos"),
    spec("feature-testing-examples/sort_with_closure.gos"),
    spec("feature-testing-examples/spawn_join.gos"),
    spec("feature-testing-examples/string_build.gos"),
    spec("feature-testing-examples/string_concatenation_stress.gos"),
    spec("feature-testing-examples/string_method_surface.gos"),
    spec("feature-testing-examples/string_unicode_boundaries.gos"),
    spec("feature-testing-examples/fast_string_path_scan.gos"),
    // Byte-range `substring` reads its source length from the O(1) string
    // header (not an O(len) strlen), so a sliding-window k-mer scan stays
    // linear; covers literal + built sources, clamping, and HashMap<String>
    // k-mer counting.
    spec("feature-testing-examples/str_substring_kmer.gos"),
    // `m.iter()` on a `&HashMap` parameter materialises real entries on the
    // compiled tiers (the receiver type is peeled past `&` before the map
    // dispatch); previously a borrowed map iterated as a bogus Vec.
    spec("feature-testing-examples/hashmap_ref_param_iter.gos"),
    spec("feature-testing-examples/time_monotonic_vs_wall.gos"),
    spec("feature-testing-examples/time_civil.gos"),
    // Zones and fixed offsets: civil fields, every layout token, calendar
    // arithmetic with clamping, DST gaps and folds, and refused locations.
    spec("feature-testing-examples/time_zone_rules.gos"),
    spec("feature-testing-examples/tw_go_block.gos"),
    spec("feature-testing-examples/trait_object_dispatch.gos"),
    Spec {
        nondeterministic: true,
        ..spec("feature-testing-examples/tuple_destructuring_loop.gos")
    },
    spec("feature-testing-examples/variable_shadowing_ladder.gos"),
    spec("feature-testing-examples/same_scope_shadow_assignment.gos"),
    spec("feature-testing-examples/literal_forms.gos"),
    spec("feature-testing-examples/loop_continue.gos"),
    spec("feature-testing-examples/match_or_patterns.gos"),
    spec("feature-testing-examples/or_patterns.gos"),
    spec("feature-testing-examples/string_match_patterns.gos"),
    spec("feature-testing-examples/string_char_needle.gos"),
    spec("feature-testing-examples/static_items.gos"),
    spec("feature-testing-examples/stdlib_expansion.gos"),
    spec("feature-testing-examples/strconv_radix_quote.gos"),
    spec("feature-testing-examples/stdlib_strings_free.gos"),
    spec("feature-testing-examples/stdlib_compiled_wiring.gos"),
    spec("feature-testing-examples/stdlib_path_free.gos"),
    spec("feature-testing-examples/json_encode_aggregates.gos"),
    spec("feature-testing-examples/vec_elem_option_accessors.gos"),
    spec("feature-testing-examples/module_impl_ordering.gos"),
    spec("feature-testing-examples/derive_ord_option_field.gos"),
    spec("feature-testing-examples/mutex_cell_across_goroutines.gos"),
    spec("feature-testing-examples/stdlib_path_glob.gos"),
    spec("feature-testing-examples/stdlib_sort_module.gos"),
    spec("feature-testing-examples/stdlib_errors_chain.gos"),
    spec("feature-testing-examples/stdlib_io_adapters.gos"),
    spec("feature-testing-examples/stdlib_time_free.gos"),
    spec("feature-testing-examples/stdlib_hash.gos"),
    spec("feature-testing-examples/stdlib_math_bits.gos"),
    spec("feature-testing-examples/stdlib_math_pred.gos"),
    spec("feature-testing-examples/stdlib_os_introspection.gos"),
    spec("feature-testing-examples/stdlib_fs_rename.gos"),
    spec("feature-testing-examples/stdlib_json_as_bool.gos"),
    spec("feature-testing-examples/stdlib_thread_yield.gos"),
    Spec {
        stdin: b"alpha\nbeta\ngamma\n",
        ..spec("feature-testing-examples/stdlib_io_read_all.gos")
    },
    Spec {
        stdin: b"one two three",
        ..spec("feature-testing-examples/stdlib_io_copy.gos")
    },
    spec("feature-testing-examples/stdlib_alias_wiring.gos"),
    spec("feature-testing-examples/stdlib_math_scalar.gos"),
    spec("feature-testing-examples/stdlib_math_const.gos"),
    spec("feature-testing-examples/stdlib_unicode_norm.gos"),
    spec("feature-testing-examples/stdlib_process.gos"),
    spec("feature-testing-examples/stdlib_time_methods.gos"),
    spec("feature-testing-examples/duration_methods.gos"),
    spec("feature-testing-examples/clock_arithmetic.gos"),
    spec("feature-testing-examples/value_enums.gos"),
    spec("feature-testing-examples/bindings_moved_into_holders.gos"),
    spec("feature-testing-examples/enum_keys.gos"),
    spec("feature-testing-examples/sets_and_maps_from_lists.gos"),
    spec("feature-testing-examples/sets_printed_inside_collections.gos"),
    spec("feature-testing-examples/keys_ordered_by_value.gos"),
    spec("feature-testing-examples/generic_functions_order_unsigned.gos"),
    spec("feature-testing-examples/generic_types_rendered.gos"),
    spec("feature-testing-examples/generic_types_with_own_text.gos"),
    spec("feature-testing-examples/collections_printed_before_a_change.gos"),
    spec("feature-testing-examples/folds_over_option_accumulators.gos"),
    spec("feature-testing-examples/collections_from_branches.gos"),
    spec("feature-testing-examples/tables_with_a_fallback.gos"),
    spec("feature-testing-examples/panics_inside_callbacks.gos"),
    spec("feature-testing-examples/iterators_freed_after_a_panic.gos"),
    spec("feature-testing-examples/results_as_keys.gos"),
    spec("feature-testing-examples/main_thread.gos"),
    spec("feature-testing-examples/runtime_version.gos"),
    spec("feature-testing-examples/regex_new_error_is_an_error.gos"),
    spec("feature-testing-examples/path_grammar_every_platform.gos"),
    spec("feature-testing-examples/flat_carrier_payload_keeps_its_children.gos"),
    spec("feature-testing-examples/owner_answered_at_two_returns.gos"),
    spec("feature-testing-examples/jit_aggregate_return_set_after_return_block.gos"),
    spec("feature-testing-examples/jit_single_field_struct_through_mut_ref.gos"),
    spec("feature-testing-examples/store_through_mut_ref.gos"),
    spec("feature-testing-examples/static_map_of_structs.gos"),
    spec("feature-testing-examples/mut_field_beside_sibling_reads.gos"),
    spec("feature-testing-examples/param_stored_into_field.gos"),
    spec("feature-testing-examples/cfg_inactive_static_mut.gos"),
    spec("feature-testing-examples/user_methods_named_like_carrier_predicates.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/mut_ref_writes_reach_defers_on_panic.gos")
    },
    spec("feature-testing-examples/flag_cell_duration.gos"),
    spec("feature-testing-examples/instant_methods.gos"),
    spec("feature-testing-examples/time_param_dispatch.gos"),
    Spec {
        // Debug execution intentionally checks overflow while an optimised
        // release build wraps, matching Rust's profile-dependent arithmetic.
        // `spec_conformance::spec_3_1_native_profiles_check_then_wrap_overflow`
        // exercises both profiles directly, so comparing this fixture's VM
        // result with LLVM release would assert a behavior that must differ.
        allow_nonzero: true,
        ..spec("feature-testing-examples/neg_int_min_wraps.gos")
    },
    spec("feature-testing-examples/stdlib_net_dns.gos"),
    spec("feature-testing-examples/stdlib_json_dynamic.gos"),
    spec("feature-testing-examples/stdlib_netip.gos"),
    spec("feature-testing-examples/stdlib_strconv.gos"),
    spec("feature-testing-examples/stdlib_fs_ops.gos"),
    spec("feature-testing-examples/stdlib_encoding_crypto.gos"),
    spec("feature-testing-examples/stdlib_text_codec.gos"),
    spec("feature-testing-examples/stdlib_pem.gos"),
    spec("feature-testing-examples/stdlib_x509.gos"),
    spec("feature-testing-examples/stdlib_archive.gos"),
    spec("feature-testing-examples/frame_array_views.gos"),
    spec("feature-testing-examples/map_slice_keys.gos"),
    spec("feature-testing-examples/map_slice_key_lookups.gos"),
    spec("feature-testing-examples/string_byte_views.gos"),
    spec("feature-testing-examples/vec_range_copies.gos"),
    spec("feature-testing-examples/json_parsed_reads.gos"),
    spec("feature-testing-examples/csv_indexed_reads.gos"),
    spec("feature-testing-examples/unicode_xid.gos"),
    spec("feature-testing-examples/char_payloads.gos"),
    spec("feature-testing-examples/ok_or_wide_errors.gos"),
    spec("feature-testing-examples/result_number_beside_struct.gos"),
    spec("feature-testing-examples/imported_type_shadows_builtin.gos"),
    spec("feature-testing-examples/shared_struct_variant_names.gos"),
    spec("feature-testing-examples/returned_tuple_option_fields.gos"),
    spec("feature-testing-examples/packed_nested_struct_jit.gos"),
    spec("feature-testing-examples/vec_copies_into_holders.gos"),
    spec("feature-testing-examples/vec_elem_option_one_field_struct.gos"),
    spec("feature-testing-examples/deeply_nested_map_copy.gos"),
    spec("feature-testing-examples/mut_enum_payload_writes.gos"),
    spec("feature-testing-examples/closure_capture_writes.gos"),
    spec("feature-testing-examples/lent_values_and_callbacks.gos"),
    spec("feature-testing-examples/chain_order_and_counts.gos"),
    spec("feature-testing-examples/nested_rows_read_and_kept.gos"),
    spec("feature-testing-examples/static_mut_by_reference.gos"),
    spec("feature-testing-examples/live_iterators_and_copies.gos"),
    spec("feature-testing-examples/fixed_array_iterators.gos"),
    spec("feature-testing-examples/callback_mut_parameters.gos"),
    spec("feature-testing-examples/values_of_their_own.gos"),
    spec("feature-testing-examples/user_iterator_items.gos"),
    spec("feature-testing-examples/items_in_function_bodies.gos"),
    spec("feature-testing-examples/modules_and_types_in_function_bodies.gos"),
    spec("feature-testing-examples/same_named_statics_in_modules.gos"),
    spec("feature-testing-examples/closure_mut_parameters.gos"),
    spec("feature-testing-examples/arena_local_sink_calls.gos"),
    spec("feature-testing-examples/const_string_tables.gos"),
    spec("feature-testing-examples/aggregate_option_fields_at_entry.gos"),
    spec("feature-testing-examples/enum_carrier_payloads.gos"),
    // An `Option` or `Result` of a struct or a by-value enum, held in a
    // local beside its discriminant: stored into a heap value's field, both
    // arms of a `Result<T, T>`, and counted fields crossing returns and `?`.
    spec("feature-testing-examples/flat_carrier_payloads.gos"),
    // An eager closure reading a `&mut` parameter sees the writes made
    // before it, and writes around it reach the caller.
    spec("feature-testing-examples/mut_ref_eager_closure_capture.gos"),
    // Big integers: operators, methods, constructors, and the checked
    // division whose zero divisor answers an error.
    spec("feature-testing-examples/big_int_methods.gos"),
    // A program type implementing `io::Reader` and `io::Writer`, reached
    // through generic bounds.
    spec("feature-testing-examples/io_reader_writer_traits.gos"),
    // A vector held past what its header's count records keeps its contents
    // while any holder lives.
    spec("feature-testing-examples/vec_header_count_saturation.gos"),
    spec("feature-testing-examples/region_vec_clone.gos"),
    spec("feature-testing-examples/enum_struct_variant_guarded_fields.gos"),
    spec("feature-testing-examples/struct_update_base.gos"),
    spec("feature-testing-examples/at_binding_subpattern.gos"),
    // `name @ pattern` and `&mut name` wherever a pattern binds, each name a
    // value of its own.
    spec("feature-testing-examples/let_at_and_reference_patterns.gos"),
    spec("feature-testing-examples/scheduler_drain.gos"),
    spec("feature-testing-examples/static_mut_basic.gos"),
    spec("feature-testing-examples/static_mut_goroutines.gos"),
    spec("feature-testing-examples/static_atomic_shared_counter.gos"),
    spec("feature-testing-examples/static_mut_through_unsafe_block.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/string_byte_at_bounds.gos")
    },
    spec("feature-testing-examples/const_index_in_bounds.gos"),
    spec("feature-testing-examples/const_arithmetic_limits.gos"),
    spec("feature-testing-examples/loop_exits_and_bare_return.gos"),
    spec("feature-testing-examples/comparison_results_used.gos"),
    spec("feature-testing-examples/match_arms_in_order.gos"),
    spec("feature-testing-examples/map_literal_distinct_keys.gos"),
    spec("feature-testing-examples/bidi_escapes_in_literals.gos"),
    spec("feature-testing-examples/custom_eq_ordered_keys.gos"),
    spec("feature-testing-examples/hash_keys_by_definition.gos"),
    spec("feature-testing-examples/closure_goroutine.gos"),
    spec("feature-testing-examples/go_stdlib_spawn.gos"),
    spec("feature-testing-examples/spawn_operand_order.gos"),
    spec("feature-testing-examples/yaml_autoderive.gos"),
    spec("feature-testing-examples/sync_map_demo.gos"),
    spec("feature-testing-examples/autoderive_int_widths.gos"),
    spec("feature-testing-examples/write_file_bytes.gos"),
    spec("feature-testing-examples/unicode_full.gos"),
    spec("feature-testing-examples/string_len_bytes.gos"),
    spec("feature-testing-examples/concurrent_atomic.gos"),
    // Same cross-goroutine-registry class as concurrent_atomic, for the
    // HashSet and VecDeque handle registries: a handle built before a
    // channel yield (which the scheduler may resume on another worker
    // thread) must stay usable afterward. A thread-local registry lost
    // the handle across the migration; the registries are now global.
    spec("feature-testing-examples/goroutine_set_handle.gos"),
    spec("feature-testing-examples/goroutine_deque_handle.gos"),
    spec("feature-testing-examples/stdlib_parity_batch.gos"),
    spec("feature-testing-examples/compress_zstd.gos"),
    spec("feature-testing-examples/compress_bzip2.gos"),
    spec("feature-testing-examples/crypto_password.gos"),
    spec("feature-testing-examples/crypto_extra.gos"),
    spec("feature-testing-examples/crypto_aead.gos"),
    spec("feature-testing-examples/encoding_xml.gos"),
    spec("feature-testing-examples/misc_class_a.gos"),
    spec("feature-testing-examples/hashmap_get_some_field.gos"),
    spec("feature-testing-examples/hashmap_field_through_result.gos"),
    Spec {
        skip_all: if cfg!(windows) {
            Some("uses Unix-only commands (printf, tr, sort, head)")
        } else {
            None
        },
        ..spec("feature-testing-examples/process_pipeline.gos")
    },
    Spec {
        skip_all: if cfg!(windows) {
            Some("uses Unix-only /bin/true and /bin/sleep")
        } else {
            None
        },
        ..spec("feature-testing-examples/process_wait_timeout.gos")
    },
    Spec {
        skip_all: if cfg!(windows) {
            Some("uses Unix-only /bin/sleep, /bin/sh, SIGTERM")
        } else {
            None
        },
        ..spec("feature-testing-examples/process_signal_group.gos")
    },
    spec("feature-testing-examples/vec_runtime_repeat.gos"),
    spec("feature-testing-examples/vec_with_capacity.gos"),
    // Push-built / runtime-repeat scalar vecs ride the VM's flat typed
    // storage (IntArray / FloatVec); the whole Vec surface, plus mixed
    // vec-vs-fixed-array structural `==`, must agree on every tier.
    spec("feature-testing-examples/vec_push_typed_storage.gos"),
    spec("feature-testing-examples/vec_swap_in_place.gos"),
    // Whole-program shapes that no single-feature fixture covered: whole-Vec
    // rebinding across passes, indexed struct-field compound assignment,
    // pre-sized containers with a Vec-as-queue walk, line-oriented byte
    // streaming, and index expressions that read through another index.
    spec("feature-testing-examples/bench_shape_buffer_pingpong.gos"),
    spec("feature-testing-examples/bench_shape_struct_array_fields.gos"),
    spec("feature-testing-examples/bench_shape_graph_and_list.gos"),
    spec("feature-testing-examples/bench_shape_byte_stream.gos"),
    spec("feature-testing-examples/bench_shape_index_chains.gos"),
    spec("feature-testing-examples/single_field_struct_field_read.gos"),
    spec("feature-testing-examples/range_non_i64.gos"),
    spec("feature-testing-examples/string_push_char.gos"),
    spec("feature-testing-examples/vec_deque.gos"),
    spec("feature-testing-examples/tuple_match_patterns.gos"),
    spec("feature-testing-examples/for_tuple_and_mut_vec.gos"),
    spec("feature-testing-examples/clone_builtin_dispatch.gos"),
    spec("feature-testing-examples/nested_vec_mutation.gos"),
    spec("feature-testing-examples/deref_string_concat.gos"),
    spec("feature-testing-examples/vec_single_field_struct.gos"),
    spec("feature-testing-examples/inline_index_remap.gos"),
    spec("feature-testing-examples/string_append_realloc.gos"),
    spec("feature-testing-examples/byte_literal_arith.gos"),
    spec("feature-testing-examples/closure_env_container_capture.gos"),
    spec("feature-testing-examples/inferred_map_dispatch.gos"),
    spec("feature-testing-examples/iterator_trait_user_impl.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/jit_panic_trace.gos")
    },
    spec("feature-testing-examples/map_entry_and_format_paths.gos"),
    spec("feature-testing-examples/nested_repeat_literal.gos"),
    spec("feature-testing-examples/range_pipeline_iter.gos"),
    // A `for` header over iterator state (a range, `.rev()`, or an adapter
    // chain over either) walks the pipeline once. Re-pulling the iterand per
    // iteration restarts it at element zero, so every tier must agree on the
    // full element sequence, the bound-local shape, and early `break`.
    spec("feature-testing-examples/for_lazy_iterator_source.gos"),
    // A `for` loop over a positional chain walks the elements its runtime
    // iterator would, in order, and its body's `continue`, `break`, labels,
    // and `return` reach the loop the source wrote.
    spec("feature-testing-examples/for_chain_loop_control.gos"),
    // Appending and dropping runs of elements - bytes of a string, scalars,
    // flat tuples, and elements that own heap values - leaves the same
    // sequence however many elements move at a time.
    spec("feature-testing-examples/vec_extend_flat_elements.gos"),
    // An `Iterator<T>` parameter receiving a range, a `.iter()`, and an
    // adapter chain. The argument's element type is often still open at the
    // call, so the parameter has to pin it through the `Iterator` constructor.
    spec("feature-testing-examples/iterator_param_argument.gos"),
    // Element bindings of a `&mut` sequence loop: scalar write-through, a
    // heap element mutated through its slot pointer, slot replacement, and a
    // shared `&[T]` binding by value. The slot-address form read a Vec header
    // out of the outer buffer and faulted natively.
    spec("feature-testing-examples/mut_ref_element_loops.gos"),
    // A nested stdlib function called by its leaf-module name, the json
    // query surface reached as methods, and `{:?}` of a variant whose
    // payload is a collection or a document. Each of these answered on one
    // tier and failed on the other.
    spec("feature-testing-examples/stdlib_leaf_calls_and_json_queries.gos"),
    // A closure route and a named-handler route registered on one router.
    // The closure form emitted an undefined `Handler::serve` and failed to
    // link, while the VM registered it fine.
    spec("feature-testing-examples/router_closure_route.gos"),
    // `Set::from(values)` where the elements come from a runtime sequence
    // rather than a literal list.
    spec("feature-testing-examples/set_from_sequence.gos"),
    spec("feature-testing-examples/seq_method_combinators.gos"),
    spec("feature-testing-examples/stdlib_slog.gos"),
    // Top-level statements (implicit `fn main`): plain, `?`-propagation,
    // mixed-with-items, and an explicit process exit code.
    spec("examples/top_level_statements.gos"),
    spec("examples/const_generics.gos"),
    spec("examples/simd_lanes.gos"),
    spec("examples/wrapping_hash.gos"),
    spec("feature-testing-examples/top_level_hello.gos"),
    spec("feature-testing-examples/top_level_question.gos"),
    spec("feature-testing-examples/top_level_mixed.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/top_level_exit_code.gos")
    },
    // Front-end features: labelled loops (`break 'l`/`continue 'l`) and
    // slice / rest patterns (`[a, b]`, `[first, ..rest]`, `[.., last]`).
    spec("feature-testing-examples/labeled_loops.gos"),
    spec("feature-testing-examples/slice_patterns.gos"),
    // SQL drivers written in Gossamer: a type implementing `sql::Driver`,
    // registered with `sql::register_native` and driven through the
    // Conn/Stmt/Rows/Tx facade, including execute ids, transactions,
    // an error from each op, and two connections at once.
    spec("feature-testing-examples/sql_native_driver.gos"),
    spec("feature-testing-examples/sql_native_driver_stateful.gos"),
    spec("feature-testing-examples/sql_driver_trait.gos"),
    // Two drivers in one program, and generic code naming `D::Conn`
    // through an `sql::Driver` bound: each instantiation reaches its own
    // driver's associated types.
    spec("feature-testing-examples/sql_two_drivers.gos"),
    // A trait method called through a generic bound reaches the bound's
    // method, writing `self` back only when the trait takes `&mut self`.
    spec("feature-testing-examples/trait_bound_method_dispatch.gos"),
    // A field-less struct crosses closures and containers as a value of
    // its own and prints as written.
    spec("feature-testing-examples/empty_struct_containers.gos"),
    // Goroutines sharing one `MutexCell` of a map of structs.
    spec("feature-testing-examples/mutex_cell_shared_map.gos"),
    // A panic or `process::exit` in a closure the runtime calls back (a
    // `sort_by` comparator, a `MutexCell` update, an iterator adapter, a SQL
    // driver op) unwinds or exits the same way on every tier.
    spec("feature-testing-examples/callback_panic_unwinds.gos"),
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/callback_exit_status.gos")
    },
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/sql_driver_exit.gos")
    },
    // Joining a child spawned after its cohort was cancelled answers what
    // the child returned.
    spec("feature-testing-examples/cohort_join_after_cancel.gos"),
    // Qualified type-path annotation (`util::Rec` in `&util::Rec` param and
    // `&mut util::Rec` param) resolves to the struct's Adt on all tiers so
    // field access lowers to a real Field projection instead of falling
    // through to the json accessor.
    spec("feature-testing-examples/cross_module_struct_fields.gos"),
    // A `..base` update copies a map, a set, a vector and a map inside a
    // sub-struct as values of their own: writes through the new struct
    // leave the base as it was, and each is freed once.
    spec("feature-testing-examples/struct_update_containers.gos"),
    // Copies made by `let`, element reads, generic calls, option and
    // variant payloads, swaps, `clone()`, closure answers, and repeat
    // literals are values of their own: writing one leaves its source.
    spec("feature-testing-examples/value_copies_independent.gos"),
    // A generic function bounded by `Iterator<Item = T>` instantiates for a
    // range argument, deciding `T` from it, and a struct field holds a range.
    spec("feature-testing-examples/generic_iterator_arguments.gos"),
    // Rebinding a `String` parameter leaves the caller's string as it was,
    // even a builder with spare capacity, and frees the callee's value.
    spec("feature-testing-examples/string_parameter_rebinding.gos"),
    // `enumerate` and `zip` over vectors, tables, and strings: each pair owns
    // its element, and a loop pulling the pairs gives each one back.
    spec("feature-testing-examples/enumerate_counted_elements.gos"),
    // Struct-`self` method JIT (Lever 1a): an all-scalar user struct whose
    // `&mut self` mutator and `&self` reader run as in-process Cranelift JIT
    // code. The struct crosses the VM<->native boundary as a flat field-slot
    // block; a `&mut self` call's in-place field mutations are written back
    // into the caller's binding. Mixed i64/f64/bool/char fields, a hot loop
    // (so the methods promote), and `&self` recursion - bit-identical across
    // the bytecode VM, Cranelift JIT, and LLVM AOT tiers.
    spec("feature-testing-examples/struct_self_jit.gos"),
    // `Vec<Vec<i64>>` / `[[i64]]` crosses the VM<->native boundary as the AOT
    // nested layout (outer vec of inner `GosVec<i64>` pointers), marshalled
    // once per source `Arc` and reused via the identity cache across repeated
    // calls. A `&[[i64]]` function called in a hot loop promotes to Cranelift
    // JIT and reads `g[i]` + iterates inner vecs - the graph-bfs shape.
    // Bit-identical across the bytecode VM, Cranelift JIT, and LLVM AOT tiers.
    spec("feature-testing-examples/vec_vec_i64_jit.gos"),
    // A recursive enum (`Node`) with a `Vec<Node>` (`List`) and a
    // `Vec<(String, Node)>` (`Map`) variant: a `parse`-like
    // `Result<Node, _>`-returning builder called in a hot loop promotes to the
    // Cranelift JIT, where its String-in / Result<enum>-out boundary marshals
    // once each. The native body builds nested `List` / `Map` DOMs (heap enum
    // nodes, `GosVec` fields, AGGR_OWNED tuple vecs) which the trampoline reads
    // back into a `Value::Variant` tree and frees - the json-serde parse shape.
    // Bit-identical across the bytecode VM, Cranelift JIT, and LLVM AOT tiers.
    spec("feature-testing-examples/json_parse_jit.gos"),
    // A `json::get` hands a handle onto the parsed document back inside an
    // `Option`, and the arm is the only name that handle has. The fixture
    // covers the three shapes that decide who gives it back: a carrier read
    // only for its arm, a carrier whose payload a combinator hands to a
    // borrowing callee, and a payload bound to a name of its own (which owns
    // the handle, so the carrier must not release it too). Bit-identical
    // across the bytecode VM, Cranelift JIT, and LLVM AOT tiers.
    spec("feature-testing-examples/json_carrier_handle_drops.gos"),
    // A read-only sequence parameter crosses a call as the caller's storage.
    // The fixture binds a scalar element of it and hands that copy on, which
    // says nothing about the buffer, and writes the caller's vector between
    // calls - so a callee holding a stale view, or one that copied when it
    // should not have, answers differently. Bit-identical across the bytecode
    // VM, Cranelift JIT, and LLVM AOT tiers.
    spec("feature-testing-examples/shared_buffer_scalar_reads.gos"),
    // Recursive heap enum crossing the JIT boundary in BOTH directions: a
    // by-value `transform(Node) -> Node` (enum in, freshly built enum out,
    // with `Vec<Node>` and `Vec<(String, Node)>` variant fields marshalled
    // each way) and a `serialize_into(&Node, &mut String)` that writes the
    // string back through the `&mut` cell. The recursive builders promote to
    // the Cranelift JIT; output is bit-identical across the VM, JIT, and AOT.
    spec("feature-testing-examples/enum_transform_jit.gos"),
    // `for (k, v)` over a `Vec<(String, Enum)>` bound from an enum-variant
    // pattern - the tuple-destructure for-vec path - plus a fixed-array
    // literal local stored as an enum payload, which must materialize a heap
    // GosVec so the nested variant iterates correctly. Bit-identical across
    // the VM, Cranelift JIT, and LLVM AOT.
    spec("feature-testing-examples/for_kv_enum_payload.gos"),
    // Display-rendering `join` on scalar / String sequences and the strict
    // `to_i64` / `to_f64` / `to_bool` String parses, which lower to the
    // `gos_rt_str_to_*_opt` Option carriers on the compiled tiers. Guards the
    // MIR dispatch wiring so the parses stay bit-identical across the VM,
    // Cranelift JIT, and LLVM AOT.
    spec("feature-testing-examples/stdlib_surface_join_parse_take.gos"),
    // Eager combinator shims index a `GosVec`, while a range is lazy iterator
    // state. A chain whose element or output type keeps it off the lazy path
    // has to snapshot its source first, so the snapshot must happen on every
    // tier: the VM walked the range while the compiled tiers read the lazy
    // handle's words as a Vec header.
    spec("feature-testing-examples/nested_vec_capture.gos"),
    // Associated types: projected through a bound, defaulted by the trait,
    // and pinned by an `Item = T` equality constraint. Each projection
    // resolves to a concrete type before lowering, so the three tiers agree.
    spec("feature-testing-examples/assoc_type_through_bound.gos"),
    spec("feature-testing-examples/assoc_type_default.gos"),
    spec("feature-testing-examples/assoc_type_binding.gos"),
    // Associated constants read through a concrete type, `Self`, and a bound
    // parameter. Each hoists to a top-level constant, so the value is the
    // same one every tier folds.
    spec("feature-testing-examples/assoc_const_read.gos"),
    Spec {
        skip_all: Some("rejected at check: the impl omits a required associated type"),
        ..spec("feature-testing-examples/assoc_missing_impl_item.gos")
    },
    Spec {
        skip_all: Some("rejected at check: the `break` label names no enclosing loop"),
        ..spec("feature-testing-examples/break_unknown_label.gos")
    },
    // Element-typed combinator surfaces: the element's own class decides the
    // runtime helper, the callback's register classes, and the terminal's
    // result type, so every tier reads the same bits.
    spec("feature-testing-examples/elemty_float_terminals.gos"),
    spec("feature-testing-examples/elemty_float_eager.gos"),
    spec("feature-testing-examples/elemty_string_closures.gos"),
    spec("feature-testing-examples/elemty_aggregate_elements.gos"),
    spec("feature-testing-examples/elemty_struct_keyed_map.gos"),
    spec("feature-testing-examples/elemty_btreemap_shapes.gos"),
    spec("feature-testing-examples/elemty_narrow_element_stride.gos"),
    // A `Vec` payload wrapped in an `Option` / `Result`: the carrier must
    // take its own reference, or `unwrap` leaves one reference with two
    // owners and the second release frees storage the first returned.
    spec("feature-testing-examples/option_vec_payload_ownership.gos"),
    // A two-word `Option` / `Result` carrier at an odd word offset inside a
    // struct, which is the shape the emitted datalayout's 8-byte `i128`
    // alignment exists for.
    spec("feature-testing-examples/carrier_at_odd_slot_offset.gos"),
    // `m.insert(k.clone(), v)` on a key that reached the frame by value:
    // the clone has to be a share of its own, or the consuming insert
    // takes the caller's.
    spec("feature-testing-examples/clone_into_consuming_call.gos"),
    // A struct taken by value and written through a `&mut self` method:
    // the frame's shallow copy has to own shares of its heap fields, or
    // the write frees what the caller still holds.
    spec("feature-testing-examples/by_value_param_owns_its_fields.gos"),
    // The test surface: a handler called in memory, and a wall clock a test
    // controls rather than waits on.
    spec("feature-testing-examples/httptest_record_and_clock.gos"),
    // Assets folded into the program at compile time, resolved against the
    // source that embeds them rather than the build's working directory.
    spec("feature-testing-examples/comptime_embedded_assets.gos"),
    // A YAML integer wider than 64 bits decodes as the nearest float, one
    // that fits `i64` or `u64` stays exact.
    spec("feature-testing-examples/yaml_wide_integers.gos"),
    spec("feature-testing-examples/yaml_parse_json_accessors.gos"),
    // A handle read out of a container, a field, or a live `Option` and handed
    // on leaves the container's own share intact.
    spec("feature-testing-examples/container_handle_reads.gos"),
    // A combinator that hands its receiver's payload on leaves it whole, and
    // `map` keeps a float, aggregate, or nested carrier answer typed.
    spec("feature-testing-examples/carrier_combinator_payloads.gos"),
    // An `f64` renders its shortest round-trip digits as a plain decimal.
    spec("feature-testing-examples/f64_display.gos"),
    // A byte window appends as a quoted JSON string escaped as `json::encode`
    // escapes one.
    spec("feature-testing-examples/string_clear_truncate.gos"),
    spec("feature-testing-examples/string_push_json_quoted.gos"),
    spec("feature-testing-examples/string_window_appends_mixed.gos"),
    spec("feature-testing-examples/hash_crc32c.gos"),
    // A scalar's text appends in place, whatever its width or spelling.
    spec("feature-testing-examples/string_append_scalars.gos"),
    // ASCII and multi-byte appends interleaved keep character indexing right.
    spec("feature-testing-examples/string_append_index_mixed.gos"),
    // Writes through places several steps deep land where the value lives.
    spec("feature-testing-examples/nested_place_writes.gos"),
    // A table answered in a carrier - popped, removed, or returned - has
    // exactly one owner whether it is read, dropped unread, or never answered.
    spec("feature-testing-examples/table_carrier_ownership.gos"),
    // An untyped integer constant is signed beside any unsigned binding, and a
    // known unsigned value keeps its place where signedness decides the result.
    spec("feature-testing-examples/integer_constant_signedness.gos"),
    // A struct, tuple-struct, or nested tuple `for` pattern destructures each
    // element as an irrefutable `let` would.
    spec("feature-testing-examples/for_compound_patterns.gos"),
    // `map` with a callback answering an `Option` / `Result` keeps the carriers.
    spec("feature-testing-examples/map_carrier_results.gos"),
    // Sequence `==` compares nested sequences, tuples, structs, and carriers
    // by content.
    spec("feature-testing-examples/sequence_structural_equality.gos"),
    // A program type named like a standard collection keeps its own methods.
    spec("feature-testing-examples/user_types_named_like_builtins.gos"),
    // Nested and `@` patterns read an enum payload at its own type, and enum
    // set / map literals key by discriminant and payload.
    spec("feature-testing-examples/enum_payload_patterns_and_keys.gos"),
    // `?` converts an error through `From`, into `errors::Error`, and in a
    // closure the `?` shapes.
    spec("feature-testing-examples/question_mark_error_conversion.gos"),
    Spec {
        skip_all: Some("rejected at check: `?` has no `From` impl to convert the error"),
        ..spec("feature-testing-examples/question_mark_no_conversion.gos")
    },
    // `math` functions in method position, and `math::log(x, base)`.
    spec("feature-testing-examples/math_methods_and_log.gos"),
    // `=` and `op=` on a field path under `or_insert` write back.
    spec("feature-testing-examples/or_insert_field_assignment.gos"),
    // Two arguments of a call in tail position that read one register.
    spec("feature-testing-examples/tail_call_shared_arguments.gos"),
    // Methods and associated functions declared on primitives, and user
    // methods named like `math` functions.
    spec("feature-testing-examples/primitive_impl_methods.gos"),
    // The `char` and integer method surface.
    spec("feature-testing-examples/primitive_method_surface.gos"),
    // `{:+}` and `{:e}` / `{:E}` format specs.
    spec("feature-testing-examples/format_sign_and_exponent.gos"),
    // `Vec::retain`, range `contains`, `Map` indexing and in-place updates.
    spec("feature-testing-examples/collection_update_surface.gos"),
    // Adapter and terminal methods on a program's own `impl Iterator`.
    spec("feature-testing-examples/user_iterator_adapters.gos"),
    // Iterators bound, stored, passed, returned, and copied as values.
    spec("feature-testing-examples/iterator_values.gos"),
    // Type parameters decided by `S: Trait<Assoc = T>` constraints.
    spec("feature-testing-examples/assoc_type_equality_generics.gos"),
    // `collect` into `Result<Vec<T>, E>` / `Option<Vec<T>>`, short-circuiting.
    spec("feature-testing-examples/fallible_collect.gos"),
    // Operator impls per right-hand type, with `type Output`.
    spec("feature-testing-examples/operator_rhs_types.gos"),
    // Typed serde over enums, and `#[rename]` / `#[skip]` / `#[default]`.
    spec("feature-testing-examples/serde_enums_and_field_attrs.gos"),
    spec("feature-testing-examples/json_encode_field_attributes.gos"),
    // YAML / TOML member order, exact u64, and `parse_all` documents as `json::Value`.
    spec("feature-testing-examples/yaml_toml_member_order.gos"),
    spec("feature-testing-examples/vec_rebound_from_branch_local.gos"),
    // Typed serde of `char`, a newtype, and a user enum as the encoded value.
    spec("feature-testing-examples/serde_chars_and_top_level_enums.gos"),
    // `time::Time`: an instant with its UTC offset, parsed, formatted,
    // shifted by durations, and compared.
    spec("feature-testing-examples/time_time.gos"),
    // Recursion past any fixed frame count, and a walk passing its graph down.
    spec("feature-testing-examples/deep_recursion.gos"),
    // `f"..."` interpolated strings in print, assignment, and return position.
    spec("feature-testing-examples/interpolated_strings.gos"),
    // `unwrap` / `unwrap_or` on an element a sequence still owns.
    spec("feature-testing-examples/borrowed_element_unwrap.gos"),
    // Published and independently computed vectors for hashes, MACs, KDFs,
    // AEADs, signatures, checksums, and decompression.
    spec("feature-testing-examples/crypto_compress_kat.gos"),
    // Length, freshness, and refusal of `crypto::rand::bytes`.
    spec("feature-testing-examples/crypto_rand_bytes.gos"),
    // UTF-16 code units, surrogate pairs, and lossy decoding.
    spec("feature-testing-examples/utf16_codec.gos"),
    // Pixels read back what was written, through a PNG round trip.
    spec("feature-testing-examples/image_pixels.gos"),
    // `Trait::method(receiver, ..)` reaches the body `receiver.method(..)` does.
    spec("feature-testing-examples/trait_qualified_calls.gos"),
    // One JSON validator: every tier's messages and positions agree.
    spec("feature-testing-examples/json_parse_errors.gos"),
    // Unsigned and narrow values through math, formatting, JSON, and parsing.
    spec("feature-testing-examples/numeric_and_json_edges.gos"),
    Spec {
        skip_all: Some("rejected at check: `min` / `max` on values that are not numbers"),
        ..spec("feature-testing-examples/scalar_bound_operand_types.gos")
    },
    // Debug rendering of strings and chars at every nesting.
    spec("feature-testing-examples/debug_quoting_strings_chars.gos"),
    // `f32` arithmetic, reductions, rendering, and JSON at single precision.
    spec("feature-testing-examples/f32_single_precision.gos"),
    // Float sequences sort by value.
    spec("feature-testing-examples/float_sort_total_order.gos"),
    // A method on a numeric literal reaches the impl its default type names.
    spec("feature-testing-examples/trait_method_on_literal.gos"),
    // `pairwise` in method form.
    spec("feature-testing-examples/iter_pairwise_method.gos"),
    // Function-local consts with heap values and calls.
    spec("feature-testing-examples/local_const_initializers.gos"),
    // Unit values in sequences, tuples, and carriers.
    spec("feature-testing-examples/unit_values_in_containers.gos"),
    // Arrays nested in arrays, tuples, structs, and map values, byte arrays
    // included, and carriers found, captured, and read out of tuples.
    spec("feature-testing-examples/nested_array_values.gos"),
    // Tail calls in `if` / `match` arms run past the VM frame limit.
    spec("feature-testing-examples/tail_calls_in_arms.gos"),
    // A closure opening a line, `let`-else over a slice with `mut`, an
    // irrefutable array pattern in `let`, negated minimum literals, and an
    // iterator stating `type Item`.
    spec("feature-testing-examples/let_patterns_and_negative_literals.gos"),
    // Operators opening a line: a closure or a statement start, inside
    // parentheses too, a sign inside a list, and `|>` continuing a pipeline.
    spec("feature-testing-examples/leading_operator_lines.gos"),
    // `<<%` / `>>%` mask the amount at the left operand's width.
    spec("feature-testing-examples/masking_shifts.gos"),
    // Parameter defaults folded from consts, associated consts, arithmetic,
    // and `comptime`, resolved where the function is declared.
    spec("feature-testing-examples/const_parameter_defaults.gos"),
    // Defaults holding variants, `None`, constructions, collections, and
    // functions, resolved where the function is declared.
    spec("feature-testing-examples/data_parameter_defaults.gos"),
    spec("feature-testing-examples/data_parameter_defaults_on_methods.gos"),
    // Field defaults: omitted fields built per construction, overrides,
    // `T {}` and `T::default()`, struct-variant defaults, generic structs,
    // defaults resolved in the declaring module, and serde decode defaults.
    spec("feature-testing-examples/struct_field_defaults.gos"),
    // Methods and trait impls in a type's body: listed traits, inherent
    // functions, enum and tuple-struct bodies, a generic iterator, and a
    // trait default method reached through a bound.
    spec("feature-testing-examples/type_body_methods.gos"),
    // Grouped `use`: paths, an alias, a path list, a nested group, and
    // entries on their own lines in one declaration.
    spec("feature-testing-examples/use_groups.gos"),
    // Narrow fields packed beside handles, a nested packed struct, and an
    // Option: stored, sorted, keyed, copied, sent, and encoded.
    spec("feature-testing-examples/packed_handle_structs.gos"),
    spec("feature-testing-examples/packed_enum_payload_children.gos"),
    // Generic types render, order, and match by each instantiation's
    // arguments: quoted parameter fields, sorted generic vectors, and
    // struct-variant literals that infer their enum's arguments.
    spec("feature-testing-examples/generic_render_and_order.gos"),
    // Associated consts in modules read from their own module.
    spec("feature-testing-examples/associated_consts_in_modules.gos"),
    // Single-name patterns decided by what the name resolves to, and
    // imported variants that share a name with another enum's.
    spec("feature-testing-examples/pattern_names_by_resolution.gos"),
    // Ranges that tile `u8`, `i8`, and `char` cover the match with no `_`.
    spec("feature-testing-examples/range_patterns_cover_types.gos"),
    // Supertrait methods, defaults, and `&mut self` methods through a bound.
    spec("feature-testing-examples/supertrait_methods_through_bounds.gos"),
    // A panic runs the pending defers of every frame it leaves: a deferred
    // unlock, a nested panic noted on the first, `&mut` writes the caller's
    // defer reads, and `main`'s defers before its report.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/defer_on_panic.gos")
    },
    // The same through compiled frames: a panic in a compiled body runs the
    // pending defers of the compiled and interpreted frames it leaves.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/defer_on_panic_compiled.gos")
    },
    // A fault in a compiled body entered through its carrier thunk unwinds
    // to the interpreted caller.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/compiled_option_fault.gos")
    },
    // A shift amount past the type's width panics with one report.
    Spec {
        allow_nonzero: true,
        ..spec("feature-testing-examples/shift_amount_out_of_range.gos")
    },
    // NaN takes one place in float order whatever its sign bit.
    spec("feature-testing-examples/float_nan_ordering.gos"),
    // Standard-stream methods answer their declared types.
    spec("feature-testing-examples/io_stream_methods_typed.gos"),
    // `DynValue` renders like the value it holds on either channel.
    spec("feature-testing-examples/dyn_value_rendering.gos"),
    // A pushed `Vec<char>` keeps flat storage on the VM.
    spec("feature-testing-examples/vm_char_vectors.gos"),
    // A narrow-element `Vec` crosses the JIT boundary at its own width.
    spec("feature-testing-examples/jit_narrow_vectors.gos"),
    spec("feature-testing-examples/jit_f32_vectors.gos"),
    spec("feature-testing-examples/jit_print_descriptors.gos"),
    spec("feature-testing-examples/jit_struct_enum_fields.gos"),
    spec("feature-testing-examples/jit_map_literal_values.gos"),
    spec("feature-testing-examples/empty_map_value_positions.gos"),
    spec("feature-testing-examples/sort_by_key_pattern_params.gos"),
    spec("feature-testing-examples/set_word_element_kinds.gos"),
    spec("feature-testing-examples/compiled_slice_spelling.gos"),
    spec("feature-testing-examples/jit_native_enum_values.gos"),
    // `step_by` advances by its step; inclusive ranges stop at their end.
    spec("feature-testing-examples/step_by_ranges.gos"),
    // `Map::inc` counts in the map's own integer value type.
    spec("feature-testing-examples/map_inc_integer_values.gos"),
    // A fieldless enum converts to its position with `as`.
    spec("feature-testing-examples/enum_as_integer.gos"),
    spec("feature-testing-examples/enum_discriminants.gos"),
    // An eager sequence closure may read `&mut self`.
    spec("feature-testing-examples/closure_reads_mut_self.gos"),
    // A sequence converts to a fixed array with `try_into`.
    spec("feature-testing-examples/vec_to_array_try_into.gos"),
    // A `&mut` element of a shared row writes its own row.
    spec("feature-testing-examples/cow_mut_ref_elements.gos"),
    // A read through a receiver every connection shares unshares nothing.
    spec("feature-testing-examples/cow_shared_receiver_reads.gos"),
    // A copy made inside a loop body takes its elements' own nested vectors.
    spec("feature-testing-examples/loop_body_copies.gos"),
    // A fused `for` steps after its body unless the body continues the loop.
    spec("feature-testing-examples/fused_loop_steps.gos"),
    spec("feature-testing-examples/fused_loop_counted_elements.gos"),
    // Map counters and reads answer each value as the type the map holds.
    spec("feature-testing-examples/map_counters_and_reads.gos"),
    // Short spellings of element reads, bounds, and collected builds answer
    // what their long forms do.
    spec("feature-testing-examples/concise_reads_and_builds.gos"),
    // A trait implemented for a standard container reaches the container.
    spec("feature-testing-examples/trait_impls_on_containers.gos"),
    // A path to an associated function is that function as a value.
    spec("feature-testing-examples/associated_fn_values.gos"),
    spec("feature-testing-examples/pushed_aggregate_children.gos"),
    Spec {
        skip_all: Some("rejected at check: stream and child methods answer their declared types"),
        ..spec("feature-testing-examples/stream_method_types_rejected.gos")
    },
    // While a call holds `&mut` to an element, nothing else may use the
    // binding: a closure the call can only reach at run time stops the
    // program with one message on every tier.
    spec("feature-testing-examples/defer_with_heap_pop.gos"),
    spec("feature-testing-examples/exclusive_element_borrow_ok.gos"),
    Spec {
        allow_nonzero: true,
        stderr_contains: Some(OVERLAPPING_GRID),
        ..spec("feature-testing-examples/exclusive_element_borrow_push.gos")
    },
    Spec {
        allow_nonzero: true,
        stderr_contains: Some(OVERLAPPING_GRID),
        ..spec("feature-testing-examples/exclusive_element_borrow_truncate.gos")
    },
    Spec {
        allow_nonzero: true,
        stderr_contains: Some(OVERLAPPING_GRID),
        ..spec("feature-testing-examples/exclusive_element_borrow_sort.gos")
    },
    Spec {
        allow_nonzero: true,
        stderr_contains: Some(OVERLAPPING_GRID),
        ..spec("feature-testing-examples/exclusive_element_borrow_swap.gos")
    },
    Spec {
        allow_nonzero: true,
        stderr_contains: Some(OVERLAPPING_GRID),
        ..spec("feature-testing-examples/exclusive_element_borrow_reassign.gos")
    },
    Spec {
        skip_all: Some(
            "rejected at check: GT0153, a closure argument captures the binding of a borrowed element",
        ),
        ..spec("feature-testing-examples/exclusive_element_borrow_rejected.gos")
    },
    spec("feature-testing-examples/mut_loop_elements.gos"),
    spec("feature-testing-examples/map_entry_call_answers.gos"),
    spec("feature-testing-examples/nested_copy_writes.gos"),
    spec("feature-testing-examples/map_through_reference.gos"),
    spec("feature-testing-examples/nested_string_maps.gos"),
    spec("feature-testing-examples/generic_debug_text.gos"),
    spec("feature-testing-examples/integer_abs.gos"),
    spec("feature-testing-examples/json_float_exponents.gos"),
    spec("feature-testing-examples/returned_parameter_moves.gos"),
    Spec {
        allow_nonzero: true,
        stderr_contains: Some("attempt to take an absolute value with overflow"),
        ..spec("feature-testing-examples/integer_abs_overflow.gos")
    },
    spec("feature-testing-examples/json_encode_map_walk.gos"),
    spec("feature-testing-examples/find_nested_row_owned.gos"),
    spec("feature-testing-examples/map_for_whole_pair.gos"),
    spec("feature-testing-examples/body_listed_iterator.gos"),
    spec("feature-testing-examples/lent_parameter_shares.gos"),
    spec("feature-testing-examples/json_rebuilt_values.gos"),
    spec("feature-testing-examples/json_changed_in_place.gos"),
    spec("feature-testing-examples/generic_to_string_by_value.gos"),
    spec("feature-testing-examples/default_arguments_by_receiver.gos"),
    spec("feature-testing-examples/json_results_with_struct_errors.gos"),
    Spec {
        allow_nonzero: true,
        stderr_contains: Some(STRUCTURALLY_MUTATED),
        ..spec("feature-testing-examples/borrowed_iter_push_pop_scalars.gos")
    },
    Spec {
        allow_nonzero: true,
        stderr_contains: Some(STRUCTURALLY_MUTATED),
        ..spec("feature-testing-examples/borrowed_iter_push_pop_strings.gos")
    },
];

const DEDICATED_FEATURE_TESTING_EXAMPLES: &[&str] = &[
    // Driven by `http_channel_pool_{vm,cranelift,llvm}` in `server_parity.rs`:
    // it needs concurrent clients, which the SPECS walk does not drive.
    "http_channel_pool.gos",
    "http_bare_handler.gos",
    "http_router_large_table.gos",
    "http_plain_fn_handler.gos",
    "http_status_reason.gos",
    "http_handler_closure_params.gos",
    "http_server_on_panic.gos",
    "http_middleware_controls.gos",
    "lifecycle_readiness_shutdown.gos",
    "http_server_object.gos",
    "http_pipelined_responses.gos",
    "http_answers_after_waiting.gos",
    "http_request_context.gos",
    "http_response_stream.gos",
    "http_served_handler_state.gos",
    "http_response_stream_kinds.gos",
    "http_added_header.gos",
    "http_generic_guard.gos",
    "http_security_headers_fill.gos",
    "http_path_params_decoded.gos",
    "http_path_params_per_request.gos",
    "http_request_cohort_arena.gos",
    "http_bare_aliases.gos",
    "http_client_cookie_jar.gos",
    "http_client_verbs.gos",
    "http_serve_tls_roundtrip.gos",
    "http_tls_server_config.gos",
    "http_server_headers.gos",
    "http_middleware_bearer.gos",
    "http_middleware_compose.gos",
    "stdlib_http_middleware_stack.gos",
    "http_middleware_ws.gos",
    "http_router_params.gos",
    "http_router_typed_params.gos",
    "http_router_chain.gos",
    "http_next_chunk.gos",
    "http_proxy_stream.gos",
    "http_raw_bytes.gos",
    "http_redirect_policy.gos",
    "http_request_headers.gos",
    "http_request_values.gos",
    "http_request_query_pairs.gos",
    "http_request_form_auth.gos",
    "http_form_file.gos",
    "http_response_headers.gos",
    "http_roundtrip.gos",
    "http_static_file.gos",
    "http_static_range.gos",
    "http_websocket_accept.gos",
    "websocket_echo.gos",
    "websocket_upgrade_on_http.gos",
    // Driven by `tests/preemption.rs` on every tier: it runs on one worker,
    // which the SPECS walk does not configure.
    "preempt_tight_loop.gos",
];

/// The walks run different fixtures at once, which is sound only while no two
/// walked fixtures name the same fixed port.
#[test]
fn walked_specs_name_distinct_fixed_ports() {
    let mut owners: std::collections::BTreeMap<u16, &str> = std::collections::BTreeMap::new();
    let mut clashes = Vec::new();
    for spec in SPECS
        .iter()
        .filter(|spec| spec.skip_all.is_none() && spec.server.is_none())
    {
        let source = fs::read_to_string(workspace_root().join(spec.path)).unwrap_or_default();
        for host in ["127.0.0.1:", "0.0.0.0:", "localhost:", "[::1]:"] {
            for (at, _) in source.match_indices(host) {
                let digits: String = source[at + host.len()..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                let Ok(port) = digits.parse::<u16>() else {
                    continue;
                };
                if port == 0 {
                    continue;
                }
                let owner = *owners.entry(port).or_insert(spec.path);
                if owner != spec.path {
                    clashes.push(format!("{}: port {port} is also {owner}'s", spec.path));
                }
            }
        }
    }
    assert!(
        clashes.is_empty(),
        "walked fixtures share fixed ports; give each its own:\n  {}",
        clashes.join("\n  "),
    );
}

#[test]
fn specs_cover_every_feature_testing_example() {
    use std::collections::BTreeSet;

    let root = workspace_root();
    let dir = root.join("feature-testing-examples");
    let on_disk: BTreeSet<String> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("gos"))
        .filter_map(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
        .collect();
    let mut covered: BTreeSet<String> = SPECS
        .iter()
        .filter_map(|spec| spec.path.strip_prefix("feature-testing-examples/"))
        .map(str::to_string)
        .collect();
    covered.extend(
        DEDICATED_FEATURE_TESTING_EXAMPLES
            .iter()
            .map(|path| (*path).to_string()),
    );
    let missing: Vec<_> = on_disk.difference(&covered).cloned().collect();
    assert!(
        missing.is_empty(),
        "feature-testing-examples fixtures missing from SPECS: {}",
        missing.join(", ")
    );
}

#[derive(Debug)]
struct Run {
    stdout: String,
    stderr: String,
    code: Option<i32>,
    /// Crash cause instead of an opaque number (signal name on unix,
    /// NTSTATUS name on Windows); `None` only if the process never
    /// reported an exit status.
    exit_text: Option<String>,
    /// True when the deadline elapsed and the child was killed.
    timed_out: bool,
    /// Executable path that was launched.
    exe: PathBuf,
    /// Space-joined command line (exe + args), for reproduction.
    cmdline: String,
    /// Working directory the child ran in.
    workdir: PathBuf,
}

fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// Renders an `ExitStatus` via the shared helper so a native-tier
/// crash reads as its cause (signal / NTSTATUS) instead of a bare
/// number. Returns `Some` whenever the process reported a status
/// (exit code or signal); `None` only if no status was collected.
fn render_status(status: std::process::ExitStatus) -> Option<String> {
    if status.code().is_some() {
        return Some(common::describe_exit(status).text);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal().is_some() {
            return Some(common::describe_exit(status).text);
        }
    }
    let _ = status;
    None
}

fn run_with_timeout(
    mut child: Child,
    stdin: &[u8],
    deadline: Instant,
    exe: PathBuf,
    cmdline: String,
    workdir: PathBuf,
) -> Run {
    // Both pipes drain while the child runs: a child that fills a pipe buffer
    // blocks on its next write until something reads.
    let stdout_reader = child.stdout.take().map(drain_pipe);
    let stderr_reader = child.stderr.take().map(drain_pipe);
    if let Some(mut sin) = child.stdin.take() {
        let _ = sin.write_all(stdin);
        drop(sin);
    }
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    dump_stuck_child_forensics(child.id());
                    // Under the gdb debug harness, interrupt instead of
                    // killing first: batch gdb then prints the inferior's
                    // backtrace into the captured stdout before exiting.
                    if env::var("GOS_PARITY_GDB").is_ok() {
                        let _ = Command::new("kill")
                            .args(["-INT", &child.id().to_string()])
                            .status();
                        std::thread::sleep(Duration::from_secs(10));
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(_) => break,
        }
    }
    let status = child.wait().expect("wait for child");
    let collect = |reader: Option<std::thread::JoinHandle<Vec<u8>>>| {
        reader.map_or_else(String::new, |handle| {
            normalize_newlines(&String::from_utf8_lossy(
                &handle.join().expect("pipe reader thread"),
            ))
        })
    };
    Run {
        stdout: collect(stdout_reader),
        stderr: collect(stderr_reader),
        code: status.code(),
        exit_text: render_status(status),
        timed_out,
        exe,
        cmdline,
        workdir,
    }
}

/// Reads `pipe` to its end on a thread of its own and answers the bytes.
fn drain_pipe(mut pipe: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

/// Dumps per-thread scheduler state of a child that outlived the run
/// deadline, so a timeout report shows WHERE the process is stuck
/// (thread names, wait channels, run state) instead of only that it
/// was killed. Best-effort: /proc reads that fail are skipped.
#[cfg(target_os = "linux")]
fn dump_stuck_child_forensics(pid: u32) {
    eprintln!("--- stuck-child forensics for pid {pid} ---");
    if let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) {
        for line in status.lines() {
            if line.starts_with("State") || line.starts_with("Threads") {
                eprintln!("  {line}");
            }
        }
    }
    if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
        for t in tasks.flatten() {
            let tid = t.file_name().to_string_lossy().to_string();
            let comm = fs::read_to_string(format!("/proc/{pid}/task/{tid}/comm"))
                .unwrap_or_default()
                .trim()
                .to_string();
            let wchan =
                fs::read_to_string(format!("/proc/{pid}/task/{tid}/wchan")).unwrap_or_default();
            // Comm may contain spaces, so the run-state field is found
            // after the last `)` of `/proc/<pid>/stat`.
            let state = fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat"))
                .ok()
                .and_then(|s| {
                    s.rsplit(')')
                        .next()
                        .and_then(|tail| tail.split_whitespace().next())
                        .map(std::string::ToString::to_string)
                })
                .unwrap_or_default();
            eprintln!("  tid={tid} comm={comm} state={state} wchan={wchan}");
        }
    }
    eprintln!("--- end forensics ---");
}

/// macOS mirror of the Linux forensics: `sample` (ships with the OS)
/// captures every thread's stack of the stuck child, so a timeout
/// report shows WHERE the process is wedged (a parked worker, a
/// spinning collector, a lost channel wakeup) instead of only that it
/// was killed. Best-effort: a missing or failing `sample` is skipped.
#[cfg(target_os = "macos")]
fn dump_stuck_child_forensics(pid: u32) {
    eprintln!("--- stuck-child forensics for pid {pid} ---");
    match Command::new("sample")
        .args([&pid.to_string(), "2", "-mayDie"])
        .output()
    {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            // The call-graph section is the useful part; the binary
            // image list below it is noise for a hang report.
            let graph = text
                .split("Binary Images:")
                .next()
                .unwrap_or(&text)
                .trim_end();
            for line in graph.lines() {
                eprintln!("  {line}");
            }
            if !out.status.success() {
                eprintln!("  (sample exited {:?})", out.status.code());
            }
        }
        Err(e) => eprintln!("  (sample unavailable: {e})"),
    }
    eprintln!("--- end forensics ---");
}

/// The Windows counterpart: `PowerShell` reports the child's CPU time, memory,
/// and the state of each thread, which tells a child still working from one
/// waiting for something that never comes.
#[cfg(windows)]
fn dump_stuck_child_forensics(pid: u32) {
    eprintln!("--- stuck-child forensics for pid {pid} ---");
    let script = format!(
        "$p = Get-Process -Id {pid}; \
         $p | Format-List CPU, WorkingSet64, PagedMemorySize64, HandleCount | Out-String; \
         $p.Threads | Format-Table Id, ThreadState, WaitReason, TotalProcessorTime | Out-String"
    );
    match Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => {
            for text in [&out.stdout, &out.stderr] {
                for line in String::from_utf8_lossy(text).lines() {
                    if !line.trim().is_empty() {
                        eprintln!("  {}", line.trim_end());
                    }
                }
            }
        }
        Err(e) => eprintln!("  (powershell unavailable: {e})"),
    }
    eprintln!("--- end forensics ---");
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn dump_stuck_child_forensics(_pid: u32) {}

/// Formats the full per-tier execution report for a CI failure dump.
/// Every field is shown even when empty so a crashed-before-output
/// tier still surfaces executable path, command line, and exit cause.
fn tier_report(label: &str, run: &Run) -> String {
    let exit = match (run.code, &run.exit_text) {
        (Some(c), Some(text)) => format!("{c} ({text})"),
        (Some(c), None) => format!("{c}"),
        (None, Some(text)) => format!("none ({text})"),
        (None, None) => "none".to_string(),
    };
    let timeout = if run.timed_out { "yes" } else { "no" };
    format!(
        "{label}:\n  exit={exit}\n  timed_out={timeout}\n  exe={}\n  cmdline={}\n  workdir={}\n  stdout={:?}\n  stderr={:?}",
        run.exe.display(),
        run.cmdline,
        run.workdir.display(),
        run.stdout,
        run.stderr,
    )
}

#[test]
fn tier_report_shows_exit_ntstatus_and_streams() {
    let run = Run {
        stdout: String::from("ok\n"),
        stderr: String::new(),
        code: Some(0),
        exit_text: Some("exit 0".to_string()),
        timed_out: false,
        exe: PathBuf::from("/tmp/gos"),
        cmdline: "/tmp/gos run examples/hello.gos".to_string(),
        workdir: PathBuf::from("/home/daniel/dev/gossamer"),
    };
    let report = tier_report("vm", &run);
    assert!(report.starts_with("vm:\n  exit=0 (exit 0)"));
    assert!(report.contains("timed_out=no"));
    assert!(report.contains("exe=/tmp/gos"));
    assert!(report.contains("cmdline=/tmp/gos run examples/hello.gos"));
    assert!(report.contains("workdir=/home/daniel/dev/gossamer"));
    assert!(report.contains("stdout=\"ok\\n\""));
    assert!(report.contains("stderr=\"\""));
}

#[test]
fn tier_report_handles_crash_and_timeout() {
    // 0xC0000005 reinterpreted as i32 is -1073741819. This is how
    // Rust's ExitStatus::code() surfaces a Windows NTSTATUS exit.
    // exit_text carries the decoded name so the CI log reads as the
    // cause, not a number.
    let run = Run {
        stdout: String::new(),
        stderr: String::from("fault"),
        code: Some(-1073741819),
        exit_text: Some("exit code 0xc0000005 (STATUS_ACCESS_VIOLATION)".to_string()),
        timed_out: true,
        exe: PathBuf::from("C:\\scratch\\hello.exe"),
        cmdline: "C:\\scratch\\hello.exe".to_string(),
        workdir: PathBuf::from("C:\\ci"),
    };
    let report = tier_report("cranelift", &run);
    assert!(report.contains("exit=-1073741819 (exit code 0xc0000005 (STATUS_ACCESS_VIOLATION))"));
    assert!(report.contains("timed_out=yes"));
    assert!(report.contains("exe=C:\\scratch\\hello.exe"));
    assert!(report.contains("stdout=\"\""));
    assert!(report.contains("stderr=\"fault\""));
}

fn run_vm(src: &Path, args: &[&str], stdin: &[u8]) -> Run {
    let gos = gos_bin();
    let mut cmd = Command::new(&gos);
    // `gos run` starts a native build unless asked for the VM, and this
    // tier is the VM with its JIT.
    cmd.arg("run").arg(src).env("GOS_RC_CHECK", "1");
    let mut parts: Vec<String> = vec![gos.display().to_string()];
    parts.push("run".to_string());
    parts.push(src.display().to_string());
    if !args.is_empty() {
        cmd.args(args);
        parts.extend(args.iter().map(std::string::ToString::to_string));
    }
    let workdir = cmd.get_current_dir().map_or_else(
        || env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        std::path::Path::to_path_buf,
    );
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos");
    run_with_timeout(
        child,
        stdin,
        Instant::now() + PER_RUN_TIMEOUT,
        gos,
        parts.join(" "),
        workdir,
    )
}

/// The pure-bytecode tier: `gos run` with the JIT switched off, so no
/// body is ever promoted to native code.
fn run_bytecode(src: &Path, args: &[&str], stdin: &[u8]) -> Run {
    let gos = gos_bin();
    let mut cmd = Command::new(&gos);
    cmd.arg("run")
        .arg(src)
        .env("GOS_JIT", "0")
        .env("GOS_RC_CHECK", "1")
        .env_remove("GOSSAMER_JIT_THRESHOLD");
    let mut parts: Vec<String> = vec!["GOS_JIT=0".to_string(), gos.display().to_string()];
    parts.push("run".to_string());
    parts.push(src.display().to_string());
    if !args.is_empty() {
        cmd.args(args);
        parts.extend(args.iter().map(std::string::ToString::to_string));
    }
    let workdir = cmd.get_current_dir().map_or_else(
        || env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        std::path::Path::to_path_buf,
    );
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos");
    run_with_timeout(
        child,
        stdin,
        Instant::now() + PER_RUN_TIMEOUT,
        gos,
        parts.join(" "),
        workdir,
    )
}

fn run_jit(src: &Path, args: &[&str], stdin: &[u8]) -> Run {
    let gos = gos_bin();
    let mut cmd = Command::new(&gos);
    cmd.arg("run")
        .arg(src)
        .env("GOSSAMER_JIT_THRESHOLD", "1")
        .env("GOSSAMER_JIT_MIN_WORK", "0")
        // Every body the JIT can lower compiles, straight-line ones
        // included, so the row exercises Cranelift on the whole program
        // rather than only on its loops.
        .env("GOSSAMER_JIT_PROMOTE_ALL", "1")
        // Makes the Cranelift tier report how many native entries it
        // installed, so `parity_walk` can prove the run was not a second
        // bytecode-VM execution wearing the JIT's label.
        .env("GOS_JIT_STATS", "1")
        .env("GOS_RC_CHECK", "1")
        .env_remove("GOS_JIT");
    let mut parts: Vec<String> = vec![
        "GOSSAMER_JIT_THRESHOLD=1".to_string(),
        "GOSSAMER_JIT_PROMOTE_ALL=1".to_string(),
        gos.display().to_string(),
    ];
    parts.push("run".to_string());
    parts.push(src.display().to_string());
    if !args.is_empty() {
        cmd.args(args);
        parts.extend(args.iter().map(std::string::ToString::to_string));
    }
    let workdir = cmd.get_current_dir().map_or_else(
        || env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        std::path::Path::to_path_buf,
    );
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gos with JIT");
    run_with_timeout(
        child,
        stdin,
        Instant::now() + PER_RUN_TIMEOUT,
        src.to_path_buf(),
        parts.join(" "),
        workdir,
    )
}

fn build_native(src: &Path, release: bool, scratch: &Path) -> Result<PathBuf, String> {
    let mut cmd = Command::new(gos_bin());
    // Every fixture's lowered MIR also passes the reference-count verifier.
    cmd.arg("build").env("GOS_VERIFY_RC", "1");
    if release {
        cmd.arg("--release");
    }
    cmd.arg("--out-dir").arg(scratch).arg(src);
    let out = cmd.output().expect("spawn gos build");
    if !out.status.success() {
        return Err(format!(
            "gos build {flag} failed:\n  stdout: {}\n  stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
            flag = if release { "--release" } else { "" },
        ));
    }
    // The unit name is manifest-derived (project id tail) for sources
    // inside a project, or the file stem for loose-file builds. Scan
    // the scratch dir for a single executable instead of guessing.
    let mut binaries: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(scratch)
        .map_err(|e| format!("read_dir {}: {e}", scratch.display()))?
        .flatten()
    {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        if is_executable(&p) {
            binaries.push(p);
        }
    }
    if binaries.is_empty() {
        return Err(format!(
            "gos build produced no executable in {}",
            scratch.display(),
        ));
    }
    if binaries.len() > 1 {
        return Err(format!(
            "gos build produced multiple executables in {}: {binaries:?}",
            scratch.display(),
        ));
    }
    Ok(binaries.into_iter().next().expect("checked len == 1"))
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

fn run_native(bin: &Path, args: &[&str], stdin: &[u8]) -> Run {
    // Debug harness mode: run the binary under gdb (its direct parent, so
    // Yama's restricted ptrace scope permits it); the deadline path sends
    // SIGINT and batch gdb prints the backtrace of wherever the inferior
    // is spinning before the kill.
    let mut cmd = if env::var("GOS_PARITY_GDB").is_ok() {
        let mut c = Command::new("gdb");
        c.args(["--batch", "-ex", "run", "-ex", "bt", "--args"]);
        c.arg(bin);
        c.args(args);
        c
    } else {
        let mut c = Command::new(bin);
        c.args(args);
        c
    };
    // A counted value reached after its last release stops the run.
    cmd.env("GOS_RC_CHECK", "1");
    let mut parts: Vec<String> = vec![bin.display().to_string()];
    parts.extend(args.iter().map(std::string::ToString::to_string));
    let workdir = cmd.get_current_dir().map_or_else(
        || env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        std::path::Path::to_path_buf,
    );
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn native binary");
    run_with_timeout(
        child,
        stdin,
        Instant::now() + PER_RUN_TIMEOUT,
        bin.to_path_buf(),
        parts.join(" "),
        workdir,
    )
}

/// Builds the binding libraries a `[rust-bindings]` fixture's project needs,
/// once per project and outside any tier's deadline.
///
/// The first `gos` command against the project builds each binding with
/// Cargo and every later one reuses the build. Charging it to whichever tier
/// happens to run first would time a Cargo build against a program's run.
fn prepare_bindings(src: &Path) -> Result<(), String> {
    static PREPARED: std::sync::OnceLock<parking_lot::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    let Some(project) = src
        .ancestors()
        .find(|dir| dir.join("project.toml").is_file())
    else {
        return Ok(());
    };
    let manifest = fs::read_to_string(project.join("project.toml")).unwrap_or_default();
    if !manifest.contains("[rust-bindings]") {
        return Ok(());
    }
    let mut prepared = PREPARED.get_or_init(Default::default).lock();
    if prepared.contains(project) {
        return Ok(());
    }
    let out = Command::new(gos_bin())
        .arg("check")
        .arg(src)
        .output()
        .expect("spawn gos check");
    if !out.status.success() {
        return Err(format!(
            "building the bindings of {} failed:\n  stderr: {}",
            project.display(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    prepared.insert(project.to_path_buf());
    Ok(())
}

fn run_tier(spec: &Spec, tier: Tier) -> Result<Run, String> {
    let src = workspace_root().join(spec.path);
    prepare_bindings(&src)?;
    match tier {
        Tier::Vm => Ok(run_vm(&src, spec.args, spec.stdin)),
        Tier::Bytecode => Ok(run_bytecode(&src, spec.args, spec.stdin)),
        Tier::Cranelift => Ok(run_jit(&src, spec.args, spec.stdin)),
        Tier::Llvm | Tier::LlvmDebug => {
            let release = tier == Tier::Llvm;
            let scratch = fresh_dir(&format!(
                "{prefix}-{tag}",
                prefix = if release { "ll" } else { "lldbg" },
                tag = file_tag(spec.path),
            ));
            let bin = build_native(&src, release, &scratch)?;
            let run = run_native(&bin, spec.args, spec.stdin);
            let _ = fs::remove_dir_all(&scratch);
            Ok(run)
        }
    }
}

fn file_tag(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("x")
        .to_string()
}

fn stdout_matches(a: &str, b: &str, nondeterministic: bool) -> bool {
    if nondeterministic {
        let mut la: Vec<&str> = a.lines().collect();
        let mut lb: Vec<&str> = b.lines().collect();
        la.sort_unstable();
        lb.sort_unstable();
        la == lb
    } else {
        a == b
    }
}

fn divergence(spec: &Spec, lhs: (Tier, &Run), rhs: (Tier, &Run)) -> Option<String> {
    if let Some(text) = spec.stderr_contains
        && let Some((tier, run)) = [lhs, rhs]
            .into_iter()
            .find(|(_, run)| !run.stderr.contains(text))
    {
        return Some(format!(
            "{path}: {t} stderr lacks {text:?}\n\n--- per-tier execution report ---\n{report}",
            path = spec.path,
            t = tier.label(),
            report = tier_report(tier.label(), run),
        ));
    }
    if !stdout_matches(&lhs.1.stdout, &rhs.1.stdout, spec.nondeterministic) {
        return Some(format!(
            "{path}: stdout diverged between {a} and {b}\n  {a}: {astdout:?}\n  {b}: {bstdout:?}\n\n--- per-tier execution report ---\n{report}",
            path = spec.path,
            a = lhs.0.label(),
            b = rhs.0.label(),
            astdout = lhs.1.stdout,
            bstdout = rhs.1.stdout,
            report = tier_report(lhs.0.label(), lhs.1) + "\n" + &tier_report(rhs.0.label(), rhs.1),
        ));
    }
    if lhs.1.code != rhs.1.code {
        return Some(format!(
            "{path}: exit code diverged: {a}={ac:?} {b}={bc:?}\n\n--- per-tier execution report ---\n{report}",
            path = spec.path,
            a = lhs.0.label(),
            ac = lhs.1.code,
            b = rhs.0.label(),
            bc = rhs.1.code,
            report = tier_report(lhs.0.label(), lhs.1) + "\n" + &tier_report(rhs.0.label(), rhs.1),
        ));
    }
    None
}

#[test]
fn vm_runs_every_example_without_crashing() {
    let _guard = PARITY_WALK_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let specs: Vec<&Spec> = SPECS
        .iter()
        .filter(|spec| {
            if let Some(reason) = spec.skip_all {
                eprintln!("skip vm: {} ({reason})", spec.path);
                return false;
            }
            // Server VM coverage lives in `web_server_smoke_vm`.
            spec.server.is_none()
        })
        .collect();
    let failures: Vec<String> = par_map_ordered(&specs, |spec| {
        let run = match run_tier(spec, Tier::Vm) {
            Ok(r) => r,
            Err(e) => {
                return Some(format!(
                    "{path}: vm error (no Run produced - tier failed before execution):\n  {e}",
                    path = spec.path,
                ));
            }
        };
        (!spec.allow_nonzero && run.code != Some(0)).then(|| {
            format!(
                "{path}: vm exit={code:?}\n\n--- per-tier execution report ---\n{report}",
                path = spec.path,
                code = run.code,
                report = tier_report(Tier::Vm.label(), &run),
            )
        })
    })
    .into_iter()
    .flatten()
    .collect();
    assert!(
        failures.is_empty(),
        "{} VM run failures:\n{}",
        failures.len(),
        failures.join("\n\n"),
    );
}

// The parity battery is split into `PARITY_GROUPS` round-robin groups
// per tier so a single failing example fails only its small group test
// (e.g. `llvm_parity_group_2`) instead of the whole "every example"
// suite - narrower to find, faster to re-run. The failure message
// still names the exact example. Keep the group tests below in sync
// with this count.
const PARITY_GROUPS: usize = 6;

macro_rules! parity_group_tests {
    ($($g:literal => $bytecode:ident, $cranelift:ident, $llvm:ident, $llvm_debug:ident, $strict:ident;)*) => {
        $(
            #[test]
            fn $bytecode() {
                parity_walk(Tier::Bytecode, $g);
            }
            #[test]
            fn $cranelift() {
                parity_walk(Tier::Cranelift, $g);
            }
            #[test]
            fn $llvm() {
                parity_walk(Tier::Llvm, $g);
            }
            #[test]
            fn $llvm_debug() {
                parity_walk(Tier::LlvmDebug, $g);
            }
            #[test]
            fn $strict() {
                strict_lowering_group($g);
            }
        )*
    };
}

parity_group_tests! {
    0 => bytecode_parity_group_0, cranelift_parity_group_0, llvm_parity_group_0, llvm_debug_parity_group_0, llvm_strict_lower_group_0;
    1 => bytecode_parity_group_1, cranelift_parity_group_1, llvm_parity_group_1, llvm_debug_parity_group_1, llvm_strict_lower_group_1;
    2 => bytecode_parity_group_2, cranelift_parity_group_2, llvm_parity_group_2, llvm_debug_parity_group_2, llvm_strict_lower_group_2;
    3 => bytecode_parity_group_3, cranelift_parity_group_3, llvm_parity_group_3, llvm_debug_parity_group_3, llvm_strict_lower_group_3;
    4 => bytecode_parity_group_4, cranelift_parity_group_4, llvm_parity_group_4, llvm_debug_parity_group_4, llvm_strict_lower_group_4;
    5 => bytecode_parity_group_5, cranelift_parity_group_5, llvm_parity_group_5, llvm_debug_parity_group_5, llvm_strict_lower_group_5;
}

/// Highest native-entry count the Cranelift tier reported on stderr, or
/// `None` when it never reported one.
///
/// `GOS_JIT_STATS=1` makes every JIT compilation attempt emit one
/// `gos-jit-stats: compiled=N` line. A program compiles more than once (the
/// VM re-promotes as new bodies get hot), so the run installed native code
/// whenever the highest reported count is non-zero.
fn jit_installed_entries(stderr: &str) -> Option<usize> {
    stderr
        .lines()
        .filter_map(|line| line.trim().strip_prefix("gos-jit-stats: compiled="))
        .filter_map(|n| n.trim().parse::<usize>().ok())
        .max()
}

/// Fixtures whose Cranelift-tier run installs no native entry, each with the
/// admission reason `GOS_JIT_TRACE` reports for it. Every other fixture must
/// compile at least one body: otherwise the "cranelift" column of the parity
/// walk is a second bytecode-VM run and proves nothing about the JIT.
///
/// The rows live in `jit_no_compile.tsv` rather than in a Rust literal so the
/// list stays one line per fixture and reads as data. Its header documents
/// each reason. Shrinking the file is the point: every row that disappears is
/// a fixture whose Cranelift column started meaning something.
fn jit_compiles_nothing() -> &'static [(String, String)] {
    static ROWS: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    ROWS.get_or_init(|| {
        include_str!("jit_no_compile.tsv")
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let (path, reason) = line.split_once('\t').unwrap_or_else(|| {
                    panic!("jit_no_compile.tsv row is not TAB-separated: {line:?}")
                });
                (path.to_string(), reason.to_string())
            })
            .collect()
    })
}

#[test]
fn jit_allowlist_rows_name_real_specs() {
    use std::collections::BTreeSet;

    let known: BTreeSet<&str> = SPECS.iter().map(|spec| spec.path).collect();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut problems = Vec::new();
    for (path, reason) in jit_compiles_nothing() {
        if !known.contains(path.as_str()) {
            problems.push(format!("{path}: not a SPECS row"));
        }
        if !seen.insert(path.as_str()) {
            problems.push(format!("{path}: duplicate row"));
        }
        if reason.is_empty() {
            problems.push(format!("{path}: empty reason"));
        }
    }
    assert!(
        problems.is_empty(),
        "jit_no_compile.tsv is stale:\n  {}",
        problems.join("\n  "),
    );
}

#[test]
fn jit_stats_line_is_parsed_from_stderr() {
    assert_eq!(
        jit_installed_entries("gos-jit-stats: compiled=0\n"),
        Some(0)
    );
    assert_eq!(
        jit_installed_entries("noise\ngos-jit-stats: compiled=3\ngos-jit-stats: compiled=1\n"),
        Some(3),
    );
    assert_eq!(jit_installed_entries("no stats here\n"), None);
}

/// Serialises every walk over `SPECS` so concurrent test functions never run
/// one fixture twice at once: a fixture's scratch paths and port are fixed by
/// its own source (notably `fs_temp_file_lifecycle.gos`'s
/// `/tmp/gossamer_test_*`). Within a walk each fixture runs once, so the walk
/// spreads its fixtures over every core.
static PARITY_WALK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn parity_walk(compiled: Tier, group: usize) {
    let _guard = PARITY_WALK_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let trace = env::var_os("GOS_PARITY_TRACE").is_some();
    let specs: Vec<&Spec> = SPECS
        .iter()
        .enumerate()
        .filter(|&(idx, spec)| {
            idx % PARITY_GROUPS == group
                && spec.skip_all.is_none()
                && spec.skip_parity.is_none()
                && spec.server.is_none()
                && !(compiled == Tier::LlvmDebug && spec.skip_debug_aot.is_some())
        })
        .map(|(_, spec)| spec)
        .collect();
    let failures: Vec<String> = par_map_ordered(&specs, |spec| {
        if trace {
            eprintln!(
                "tier-parity: {} group {group}: {}",
                compiled.label(),
                spec.path
            );
        }
        spec_parity_failures(spec, compiled)
    })
    .into_iter()
    .flatten()
    .collect();
    assert!(
        failures.is_empty(),
        "{} {} parity failures:\n{}",
        failures.len(),
        compiled.label(),
        failures.join("\n\n"),
    );
}

/// Every way one fixture's `compiled` run disagrees with its VM run.
fn spec_parity_failures(spec: &Spec, compiled: Tier) -> Vec<String> {
    let mut failures = Vec::new();
    let vm = match run_tier(spec, Tier::Vm) {
        Ok(r) => r,
        Err(e) => {
            failures.push(format!(
                "{path}: vm error (no Run produced - tier failed before execution):\n  {e}",
                path = spec.path,
            ));
            return failures;
        }
    };
    let other = match run_tier(spec, compiled) {
        Ok(r) => r,
        Err(e) => {
            failures.push(format!(
                "{path}: {tier} error (no Run produced - tier failed before execution):\n  {e}",
                path = spec.path,
                tier = compiled.label(),
            ));
            return failures;
        }
    };
    if let Some(d) = divergence(spec, (Tier::Vm, &vm), (compiled, &other)) {
        failures.push(d);
    }
    if compiled == Tier::Cranelift {
        let allowlisted = jit_compiles_nothing()
            .iter()
            .any(|(path, _)| path == spec.path);
        let installed = jit_installed_entries(&other.stderr).unwrap_or(0);
        if !allowlisted && installed == 0 {
            failures.push(format!(
                "{path}: the cranelift tier installed no native entry, so this row \
                 compared the bytecode VM against itself. Run `GOS_JIT_TRACE=1 \
                 GOSSAMER_JIT_PROMOTE_ALL=1 gos run {path}` to see which admission \
                 rule excluded every body, then either restore JIT coverage or add \
                 the fixture to jit_no_compile.tsv with the reason.",
                path = spec.path,
            ));
        }
        if allowlisted && installed > 0 {
            failures.push(format!(
                "{path}: listed in jit_no_compile.tsv but the cranelift tier \
                 installed {installed} native entries. Delete the row - this \
                 fixture now exercises the JIT.",
                path = spec.path,
            ));
        }
    }
    failures
}

#[cfg(test)]
mod evidence_ledger_tests {
    use super::{DEDICATED_FEATURE_TESTING_EXAMPLES, SPECS};

    /// The stdlib evidence ledger claims that every fixture it cites runs
    /// on each tier and each host in the CI matrix. That is only true of a
    /// program registered here - in SPECS, or driven by a dedicated test -
    /// so the two must agree.
    #[test]
    fn every_cited_fixture_is_registered_for_tier_parity() {
        for (item, fixtures) in gossamer_std::manifest::feature_status::ITEM_FIXTURES {
            for fixture in *fixtures {
                let dedicated = fixture
                    .strip_prefix("feature-testing-examples/")
                    .is_some_and(|name| DEDICATED_FEATURE_TESTING_EXAMPLES.contains(&name));
                assert!(
                    dedicated || SPECS.iter().any(|spec| spec.path == *fixture),
                    "{item} cites {fixture}, which is not registered in SPECS or run by \
                     a dedicated test, so it does not run across tiers or hosts"
                );
            }
        }
    }
}
