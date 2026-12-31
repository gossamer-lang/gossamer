#![allow(clippy::too_many_lines, clippy::wildcard_imports)]
use super::*;
use gossamer_types::Ty;
use std::path::PathBuf;

// The JIT backend: real Cranelift on native, a no-op stub on wasm32
// (Cranelift has no wasm target). The stub's `has_worthy_jit_body`
// always returns `false`, so the compile path below never runs there.
#[cfg(target_arch = "wasm32")]
use crate::jit_stub as jit_backend;
#[cfg(not(target_arch = "wasm32"))]
use gossamer_codegen_cranelift as jit_backend;

impl Vm {
    /// Builds a VM pre-populated with the built-in intrinsics.
    #[must_use]
    pub fn new() -> Self {
        let mut vm = Self {
            globals: Arc::new(rustc_hash::FxHashMap::default()),
            prelude: builtins::prelude_globals(),
            free_fn_names: Arc::new(rustc_hash::FxHashSet::default()),
            param_dispatch: Arc::new(crate::compile::ParamDispatch::default()),
            bare_fn_depth: rustc_hash::FxHashMap::default(),
            cell_variants: false,
            qualified_names: RefCell::new(Vec::new()),
            pool: RefCell::new(FramePool::default()),
            mir_bodies: RefCell::new(None),
            jit_source_locations: RefCell::new(None),
            tcx_snapshot: RefCell::new(None),
            enum_shape_defs: RefCell::new(None),
            enum_shape_handles: RefCell::new(None),
            struct_shape_defs: RefCell::new(None),
            struct_shape_handles: RefCell::new(None),
            jit_eager_names: RefCell::new(Arc::new(std::collections::HashSet::new())),
            entry_points: RefCell::new(Vec::new()),
            jit_cache_key: RefCell::new(None),
            jit_droppable: Cell::new(false),
            jit: parking_lot::RwLock::new(JitState::default()),
            jit_override_count: AtomicUsize::new(0),
            jit_graph_cache: crate::jit_call::GraphCache::default(),
            jit_counters: JitCounters::default(),
            chunk_state_arena: RefCell::new(Vec::new()),
            chunk_state_map: RefCell::new(HashMap::new()),
            chunk_state_last: Cell::new(None),
            globals_generation: Cell::new(1),
            user_comparators: RefCell::new(rustc_hash::FxHashMap::default()),
            user_function_kinds: RefCell::new(rustc_hash::FxHashMap::default()),
            call_stack: RefCell::new(Vec::new()),
            native_fault_frames: RefCell::new(Vec::new()),
            call_depth: Cell::new(0),
            #[cfg(target_arch = "wasm32")]
            nested_applies: Cell::new(0),
            heap_frame_bytes: Cell::new(0),
            source_map: None,
            collect_comptime: Cell::new(false),
            comptime_folds: RefCell::new(Vec::new()),
            comptime_origins: RefCell::new(Vec::new()),
            comptime_gate: Cell::new(false),
        };
        // Late-registered binding natives go into the per-Vm overlay
        // because they can be added between Vm constructions; the
        // OnceLock prelude is frozen at first access.
        let overlay = Arc::get_mut(&mut vm.globals).expect("fresh Vm globals are uniquely owned");
        for (name, value) in crate::external_natives::external_natives_snapshot() {
            overlay.insert(name, Global::Value(value));
        }
        vm
    }

    /// Builds a VM from a pre-populated `globals` map. Used by
    /// `Op::Spawn` so a freshly spawned goroutine runs the callee
    /// through the bytecode VM with the parent's `Arc<FnChunk>`
    /// graph shared (chunks are immutable + `Sync`). The child has
    /// its own per-`Vm` cache state and JIT slot - see [`Self::jit`]
    /// for why JIT state can't cross threads.
    #[must_use]
    pub(crate) fn with_globals(
        globals: Arc<rustc_hash::FxHashMap<&'static str, Global>>,
        mir_bodies: Option<Arc<Vec<Body>>>,
        tcx_snapshot: Option<Arc<TyCtxt>>,
        enum_shape_defs: Option<Arc<std::collections::HashMap<u32, u32>>>,
        enum_shape_handles: Option<Arc<Vec<Arc<crate::value::NativeEnumShape>>>>,
        struct_shape_defs: Option<Arc<std::collections::HashMap<Ty, u32>>>,
        struct_shape_handles: Option<Arc<Vec<Arc<crate::value::NativeStructShape>>>>,
        jit_eager_names: Arc<std::collections::HashSet<String>>,
        jit_cache_key: Option<Arc<str>>,
    ) -> Self {
        Self {
            globals,
            prelude: builtins::prelude_globals(),
            free_fn_names: Arc::new(rustc_hash::FxHashSet::default()),
            param_dispatch: Arc::new(crate::compile::ParamDispatch::default()),
            bare_fn_depth: rustc_hash::FxHashMap::default(),
            cell_variants: false,
            qualified_names: RefCell::new(Vec::new()),
            pool: RefCell::new(FramePool::default()),
            mir_bodies: RefCell::new(mir_bodies),
            jit_source_locations: RefCell::new(None),
            tcx_snapshot: RefCell::new(tcx_snapshot),
            enum_shape_defs: RefCell::new(enum_shape_defs),
            enum_shape_handles: RefCell::new(enum_shape_handles),
            struct_shape_defs: RefCell::new(struct_shape_defs),
            struct_shape_handles: RefCell::new(struct_shape_handles),
            jit_eager_names: RefCell::new(jit_eager_names),
            entry_points: RefCell::new(Vec::new()),
            jit_cache_key: RefCell::new(jit_cache_key),
            // Worker VMs run pool tasks back-to-back; `reset_after_task`
            // manages their MIR lifetime, so they never self-drop.
            jit_droppable: Cell::new(false),
            jit: parking_lot::RwLock::new(JitState::default()),
            jit_override_count: AtomicUsize::new(0),
            jit_graph_cache: crate::jit_call::GraphCache::default(),
            jit_counters: JitCounters::default(),
            chunk_state_arena: RefCell::new(Vec::new()),
            chunk_state_map: RefCell::new(HashMap::new()),
            chunk_state_last: Cell::new(None),
            globals_generation: Cell::new(1),
            user_comparators: RefCell::new(rustc_hash::FxHashMap::default()),
            user_function_kinds: RefCell::new(rustc_hash::FxHashMap::default()),
            call_stack: RefCell::new(Vec::new()),
            native_fault_frames: RefCell::new(Vec::new()),
            call_depth: Cell::new(0),
            #[cfg(target_arch = "wasm32")]
            nested_applies: Cell::new(0),
            heap_frame_bytes: Cell::new(0),
            // Worker VMs run already-compiled chunks; the source map is
            // a compile-time input only, and `Op::CovHit` bumps the
            // global table regardless of which Vm executes the chunk.
            source_map: None,
            // Comptime folding is a main-VM compile-time concern only.
            collect_comptime: Cell::new(false),
            comptime_folds: RefCell::new(Vec::new()),
            comptime_origins: RefCell::new(Vec::new()),
            // The spawner stamps this from its own state; a pooled
            // worker `Vm` is reused across programs, so the flag is
            // re-stamped per task rather than assumed.
            comptime_gate: Cell::new(false),
        }
    }

    /// Names this `Vm` will be asked to call, which bounds the bodies its
    /// promotion snapshot keeps. Call it before [`Vm::load`], which is where
    /// the snapshot is built.
    ///
    /// The default is to name nothing, which keeps every body: a host that
    /// has not said what it calls gets a snapshot that covers whatever it
    /// does. A host that knows - a program runner naming `main`, a test
    /// runner naming each test, a benchmark runner naming each benchmark -
    /// says so and pays for those bodies only. Naming a body the host then
    /// does not call costs nothing; failing to name one it does call leaves
    /// that body on the bytecode tier, which is why the default names
    /// nothing rather than guessing an entry.
    pub fn set_entry_points(&self, names: &[String]) {
        self.entry_points.replace(names.to_vec());
    }

    /// Returns deferred-JIT counters and the current native dispatch footprint.
    /// Reading this snapshot does not compile, promote, or otherwise alter the
    /// VM's execution policy.
    #[must_use]
    pub fn jit_metrics(&self) -> JitMetrics {
        let state = self.jit.read();
        let graph = self.jit_graph_cache.metrics();
        JitMetrics {
            tier_up_requests: self.jit_counters.tier_up_requests.get(),
            work_floor_deferrals: self.jit_counters.work_floor_deferrals.get(),
            compile_attempts: self.jit_counters.compile_attempts.get(),
            successful_compiles: self.jit_counters.successful_compiles.get(),
            resident_functions: state.chunk_overrides.len(),
            discarded_artifacts: self.jit_counters.discarded_artifacts.get(),
            released_snapshots: self.jit_counters.released_snapshots.get(),
            reused_artifacts: self.jit_counters.reused_artifacts.get(),
            ram_skipped_compiles: self.jit_counters.ram_skipped_compiles.get(),
            code_size_skipped_compiles: self.jit_counters.code_size_skipped_compiles.get(),
            last_observed_rss_bytes: self.jit_counters.last_observed_rss_bytes.get(),
            peak_observed_rss_bytes: self.jit_counters.peak_observed_rss_bytes.get(),
            total_compile_time_us: self.jit_counters.total_compile_time_us.get(),
            last_compile_time_us: self.jit_counters.last_compile_time_us.get(),
            promoted_functions: self.jit_counters.promoted_functions.get(),
            last_promoted_functions: self.jit_counters.last_promoted_functions.get(),
            emitted_code_bytes: self.jit_counters.emitted_code_bytes.get(),
            last_emitted_code_bytes: self.jit_counters.last_emitted_code_bytes.get(),
            saved_vm_instructions: self.jit_counters.saved_vm_instructions.get(),
            graph_cache_bytes: graph.bytes,
            graph_cache_hits: graph.hits,
            graph_cache_misses: graph.misses,
            graph_cache_evictions: graph.evictions,
            retained_jit_preparation_bytes: self.jit_counters.retained_jit_preparation_bytes.get(),
            pre_admission_skipped_compiles: self.jit_counters.pre_admission_skipped_compiles.get(),
        }
    }

    /// Publishes the source map used to resolve runtime traceback locations
    /// and, when coverage is active, statement coverage positions. Must be
    /// called before [`Self::load`].
    pub fn set_source_map(&mut self, map: Arc<gossamer_lex::SourceMap>) {
        self.source_map = Some(map);
    }

    /// Releases the full source map after bytecode loading. Chunks retain only
    /// their compact, resolved traceback locations.
    pub fn clear_source_map(&mut self) {
        self.source_map = None;
    }

    /// True when coverage recording should be instrumented for this
    /// load: the runtime flag is on and a source map is published.
    /// Gates both the `Op::CovHit` emission and the JIT (native code
    /// carries no coverage ops, so coverage runs stay on bytecode).
    #[must_use]
    pub(crate) fn coverage_active(&self) -> bool {
        gossamer_runtime::coverage::enabled() && self.source_map.is_some()
    }

    /// The source map to thread into the compiler for coverage, or
    /// `None` when coverage is not active for this load. Returns an
    /// `Arc` clone (a refcount bump) so the caller holds an owned
    /// handle that doesn't borrow `self` across the `&mut self`
    /// compilation passes.
    fn coverage_source_map(&self) -> Option<Arc<gossamer_lex::SourceMap>> {
        if self.coverage_active() {
            self.source_map.clone()
        } else {
            None
        }
    }

    /// Source map used for runtime traceback locations. Unlike the coverage
    /// view, this is available whenever a caller published a map before load.
    fn diagnostic_source_map(&self) -> Option<Arc<gossamer_lex::SourceMap>> {
        self.source_map.clone()
    }

    /// Two-tier global lookup: per-Vm overlay first, then shared
    /// prelude on miss. Returns a cloned [`Global`] (Arc-clone for
    /// the heavy variants; refcount bump only).
    #[inline]
    #[must_use]
    pub(crate) fn lookup_global(&self, name: &str) -> Option<Global> {
        if let Some(g) = self.globals.get(name) {
            return Some(g.clone());
        }
        if self.comptime_denial(name).is_some() {
            return None;
        }
        self.prelude.get(name).cloned()
    }

    /// Borrowed two-tier lookup - caller doesn't need a clone.
    #[inline]
    #[must_use]
    pub(crate) fn lookup_global_ref(&self, name: &str) -> Option<&Global> {
        if let Some(g) = self.globals.get(name) {
            return Some(g);
        }
        if self.comptime_denial(name).is_some() {
            return None;
        }
        self.prelude.get(name)
    }

    /// Whether this `Vm` is subject to the compile-time capability
    /// policy.
    pub fn set_comptime_gate(&self, on: bool) {
        self.comptime_gate.set(on);
    }

    /// The capability `name` needs when the compile-time policy in
    /// force refuses it, or `None` when the call is permitted or this
    /// `Vm` is not folding.
    ///
    /// A user item shadows a builtin in the per-Vm overlay, so this is
    /// consulted only after the overlay misses: a program's own
    /// function named `write` is never a capability.
    #[inline]
    #[must_use]
    pub(crate) fn comptime_denial(
        &self,
        name: &str,
    ) -> Option<gossamer_runtime::comptime_policy::Capability> {
        if !self.comptime_gate.get() {
            return None;
        }
        crate::comptime_gate::denied(name, gossamer_runtime::comptime_policy::level())
    }

    /// The error a failed name resolution should report: a capability
    /// denial when the compile-time policy withheld the name, and an
    /// ordinary unresolved-name failure otherwise.
    #[must_use]
    pub(crate) fn unresolved(&self, name: &str) -> RuntimeError {
        match self.comptime_denial(name) {
            Some(capability) => RuntimeError::ComptimeDenied(
                gossamer_runtime::comptime_policy::Denied {
                    operation: crate::comptime_gate::operation_spelling(name),
                    capability,
                    level: gossamer_runtime::comptime_policy::level(),
                    path: None,
                }
                .to_string(),
            ),
            None => RuntimeError::UnresolvedName(name.to_string()),
        }
    }

    /// Bumps the `globals_generation` counter and returns the new
    /// value. Call from any code path that mutates `globals` after
    /// `Vm::new` / `Vm::with_globals` have returned. Inline caches
    /// stamped with an older value will be treated as misses and
    /// re-resolved against the new map.
    pub fn bump_globals_generation(&self) -> u32 {
        let next = self.globals_generation.get().wrapping_add(1);
        // Skip 0 on wrap so the empty-slot sentinel stays distinct
        // from a real generation. Wrapping after 4 billion mutations
        // is purely defensive - we never expect to get there in a
        // single program run.
        let next = if next == 0 { 1 } else { next };
        self.globals_generation.set(next);
        next
    }

    /// Snapshot of the current globals generation. IC slot writers
    /// stamp the value they observed; readers re-validate against
    /// the live counter.
    #[inline]
    #[must_use]
    pub fn globals_generation(&self) -> u32 {
        self.globals_generation.get()
    }

    /// Test-only override that lets the test suite drive the
    /// generation counter to a specific value (e.g. `u32::MAX` to
    /// force the wrap-skips-zero path). Production code never needs
    /// this - it always uses [`Self::bump_globals_generation`].
    #[doc(hidden)]
    pub fn set_globals_generation_for_test(&self, value: u32) {
        self.globals_generation.set(value);
    }

    /// Trims per-`Vm` mutable buffers back toward a steady-state
    /// floor after a goroutine task completes. Without this, a
    /// worker `Vm` that handled one large goroutine carries that
    /// goroutine's high-water mark for the rest of the program;
    /// Short-lived goroutines would otherwise leave every worker
    /// holding the union of every register file they ever saw.
    /// Cheap to call between tasks: a few `Vec` truncations and
    /// `shrink_to_fit` calls.
    pub(crate) fn reset_after_task(&mut self) {
        self.pool.borrow_mut().shrink_to(4);
        // Free any marshalled graphs cached for the task that just finished:
        // a worker VM is reused across tasks, so the next task's graph Arcs
        // must not alias a prior task's native marshalling.
        self.jit_graph_cache.clear();
        // Clear this goroutine-worker's traceback frames so the next
        // task starts with an empty call stack rather than inheriting
        // stale frames from the one that just finished.
        let mut call_stack = self.call_stack.borrow_mut();
        call_stack.clear();
        call_stack.shrink_to_fit();
        // A worker task is an execution boundary. Its JIT snapshot is only a
        // deferred compile input, never bytecode runtime state, so retaining
        // it in a thread-local worker would pin a whole program after the
        // task completed. A worker that already compiled retains its artifact;
        // a later task safely stays on bytecode if it did not tier up here.
        self.release_deferred_jit_snapshots();
    }

    /// Frees MIR bodies and the `TyCtxt` snapshot retained for deferred JIT.
    /// After JIT compilation fires (or is skipped), these are never read
    /// again on the main `Vm` - goroutines have already cloned their own Arcs.
    /// Call once after `vm.call()` returns to reclaim the per-program MIR
    /// allocation before the goroutine-join phase.
    pub fn release_jit_prelude(&mut self) {
        self.release_deferred_jit_snapshots();
        // The chunk-state arena (per-call IC slots, hot counters)
        // can grow large for big programs. Trim it back to the
        // steady-state floor while goroutines drain.
        self.chunk_state_arena.borrow_mut().shrink_to_fit();
        self.chunk_state_map.borrow_mut().shrink_to_fit();
    }

    /// Drops the compiler-only state retained for deferred JIT. This takes
    /// `&self` because each component is independently owned behind a
    /// `RefCell`; execution only ever reads these before a tier-up starts.
    /// Returns whether it released anything, which keeps metrics idempotent.
    fn release_deferred_jit_snapshots(&self) -> bool {
        let had_snapshot = self.mir_bodies.borrow().is_some()
            || self.tcx_snapshot.borrow().is_some()
            || self.enum_shape_defs.borrow().is_some()
            || self.struct_shape_defs.borrow().is_some()
            || !self.jit_eager_names.borrow().is_empty()
            || self.jit_cache_key.borrow().is_some();
        *self.mir_bodies.borrow_mut() = None;
        *self.tcx_snapshot.borrow_mut() = None;
        *self.enum_shape_defs.borrow_mut() = None;
        *self.struct_shape_defs.borrow_mut() = None;
        *self.jit_eager_names.borrow_mut() = Arc::new(std::collections::HashSet::new());
        *self.jit_cache_key.borrow_mut() = None;
        self.jit_counters.retained_preparation_bytes(0);
        if had_snapshot {
            self.jit_counters.snapshots_released();
        }
        had_snapshot
    }

    /// Enables comptime folding: the next [`Self::load`] evaluates every
    /// `comptime { ... }` block and `comptime fn` call and records the
    /// results, drainable with [`Self::take_comptime_folds`].
    pub fn set_collect_comptime(&self, on: bool) {
        self.collect_comptime.set(on);
    }

    /// Drains the comptime evaluation results gathered by the last
    /// [`Self::load`] (empty unless [`Self::set_collect_comptime`] was
    /// set). Each entry is `(span, raw, Ok(value) | Err(message))`, where
    /// `raw` marks a `codegen!` region spliced as source.
    /// Records which file each `(start, end)` range of the unit about to be
    /// loaded was written in, outermost first, so a comptime region reads
    /// relative to its own file.
    pub fn set_comptime_origins(&self, origins: Vec<crate::comptime::ComptimeOrigin>) {
        *self.comptime_origins.borrow_mut() = origins;
    }

    pub fn take_comptime_folds(&self) -> Vec<crate::vm::ComptimeFold> {
        std::mem::take(&mut self.comptime_folds.borrow_mut())
    }

    /// Compiles and registers every `fn`/`const`/`static`/impl item in
    /// `program`. ADT constructors register first, then each
    /// `const`/`static` initializer is evaluated by compiling it to a
    /// synthetic nullary chunk and running it on the VM, then functions
    /// compile last (so they inline the now-known const values). Items
    /// the VM can't lower produce a runtime error.
    ///
    /// `tcx` is taken by value: the JIT prepass drives
    /// [`gossamer_mir::lower_program`] (which interns inferred types
    /// during lowering) and the resulting interner is then moved into
    /// the deferred-JIT snapshot. Ownership transfer avoids both a
    /// clone and the earlier `mem::take`-on-a-borrow footgun (which
    /// silently emptied the caller's interner, breaking any second
    /// `load` on the same `tcx`). Callers that need the `tcx`
    /// afterwards must clone before calling.
    pub fn load(
        &mut self,
        source: &HirProgram,
        tcx: TyCtxt,
        enable_inlining: bool,
    ) -> RuntimeResult<()> {
        let mut tcx = tcx;
        self.jit.write().compiled = JitCompileState::Unprepared;
        // Every tier calls a foreign function through the one dispatcher
        // name: bytecode reaches the native builtin, MIR an intrinsic.
        let routed = gossamer_hir::route_foreign_calls(source, &mut tcx);
        let program = routed.as_ref().unwrap_or(source);
        self.param_dispatch = Arc::new(crate::compile::ParamDispatch::build(program, &mut tcx));
        // Prepass: collect struct field orderings so `__struct`
        // can place literal fields in declaration order and the
        // VM compiler can emit compile-time offset reads.
        // Two maps: `name_layouts` (by struct name) for the
        // runtime `__struct` reorder, and `def_layouts` (by
        // DefId) for compile-time offset resolution.
        let mut name_layouts: HashMap<String, Vec<String>> = HashMap::new();
        // Fields a struct declared `u64` / `usize`: `{:?}` reads them as
        // unsigned, so a value at or above `i64::MAX` renders as its own
        // decimal rather than the negative the same bits spell.
        let mut uint_fields: HashMap<String, Vec<String>> = HashMap::new();
        let mut def_layouts: HashMap<gossamer_resolve::DefId, Vec<String>> = HashMap::new();
        // A struct's values carry its module-qualified identity; a bare name
        // also reaches its layout when no other module declares that name.
        let mut bare_struct_names: HashMap<String, Option<String>> = HashMap::new();
        // Trivial-wrapper table. `fn fsqrt(x: f64) -> f64 { math::sqrt(x) }`
        // and similar single-expression passthroughs get recorded
        // so the compiler can emit the intrinsic directly at
        // every call site, skipping an entire function frame per
        // call.
        let mut wrappers: HashMap<String, Vec<String>> = HashMap::new();
        // User-function inlining table. A free function whose body is a
        // single side-effect-transparent tail expression (`fn mat_a(i, j)
        // -> f64 { … }`) is re-compiled directly at each call site,
        // skipping the per-call frame. Built once here; consulted while
        // compiling every function body in pass C.
        let mut inline_fns = crate::compile::InlinableFns::new();
        let mut fn_param_tys = crate::compile::FnParamTypes::new();
        // Which by-value container parameters the callee only reads. The same
        // analysis decides the copy on the compiled tiers, so a call that
        // shares the caller's storage there shares it here too.
        let mut fn_param_shareable = crate::compile::FnParamShareable::new();
        {
            let by_def = gossamer_mir::collect_shareable_params(program, &tcx);
            for item in &program.items {
                if let HirItemKind::Fn(decl) = &item.kind
                    && let Some(def) = item.def
                    && let Some(shares) = by_def.get(&def)
                {
                    // Bytecode runs a generic body for every instantiation, so
                    // only an answer that holds for all of them shares here.
                    let flags: Vec<bool> =
                        shares.iter().map(|share| share.holds(&tcx, &[])).collect();
                    fn_param_shareable.insert(decl.name.name.clone(), flags.clone());
                    if !item.module_path.is_empty() {
                        fn_param_shareable.insert(
                            format!("{}::{}", item.module_path.join("::"), decl.name.name),
                            flags.clone(),
                        );
                    }
                }
            }
        }
        // A bare name belongs to the nearest declaration: the entry file's
        // own function before a sibling module's, which is the one a bare
        // call resolves to on every other tier. Depth decides, so the order
        // the modules are walked in does not.
        let mut bare_fn_depth: HashMap<String, usize> = HashMap::new();
        // A struct variant is built by `__struct` under its own name, so it
        // takes its declared field order as a struct does; every literal then
        // keeps one layout whatever order it names the fields in. A name two
        // enums declare with different fields has no one layout to take.
        let mut variant_layouts: HashMap<String, Option<Vec<String>>> = HashMap::new();
        for item in &program.items {
            if let HirItemKind::Adt(adt) = &item.kind
                && let gossamer_hir::HirAdtKind::Enum(variants) = &adt.kind
            {
                for variant in variants {
                    let Some(fields) = &variant.struct_fields else {
                        continue;
                    };
                    let names: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
                    variant_layouts
                        .entry(variant.name.name.clone())
                        .and_modify(|held| {
                            if held.as_ref() != Some(&names) {
                                *held = None;
                            }
                        })
                        .or_insert(Some(names));
                }
            }
        }
        for item in &program.items {
            let module_prefix = if item.module_path.is_empty() {
                None
            } else {
                Some(item.module_path.join("::"))
            };
            match &item.kind {
                HirItemKind::Adt(adt) => {
                    if let gossamer_hir::HirAdtKind::Struct(fields) = &adt.kind {
                        let names: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
                        let identity = struct_identity(&item.module_path, &adt.name.name);
                        bare_struct_names
                            .entry(adt.name.name.clone())
                            .and_modify(|unique| *unique = None)
                            .or_insert_with(|| Some(identity.clone()));
                        name_layouts.insert(identity.clone(), names.clone());
                        if let Some(def) = item.def {
                            let unsigned: Vec<String> = tcx
                                .struct_field_tys(def)
                                .map(<[gossamer_types::Ty]>::to_vec)
                                .unwrap_or_default()
                                .iter()
                                .zip(names.iter())
                                .filter(|(ty, _)| {
                                    matches!(
                                        tcx.kind(**ty),
                                        Some(gossamer_types::TyKind::Int(
                                            gossamer_types::IntTy::U64
                                                | gossamer_types::IntTy::Usize
                                        ))
                                    )
                                })
                                .map(|(_, name)| name.clone())
                                .collect();
                            if !unsigned.is_empty() {
                                uint_fields.insert(identity.clone(), unsigned);
                            }
                            def_layouts.insert(def, names);
                        }
                    }
                }
                HirItemKind::Fn(decl) => {
                    let params: Vec<Ty> = decl.params.iter().map(|p| p.ty).collect();
                    let depth = item.module_path.len();
                    let nearest = bare_fn_depth
                        .get(&decl.name.name)
                        .is_none_or(|claimed| depth < *claimed);
                    if nearest {
                        bare_fn_depth.insert(decl.name.name.clone(), depth);
                    }
                    if nearest {
                        fn_param_tys.insert(decl.name.name.clone(), params.clone());
                    }
                    if let Some(prefix) = &module_prefix {
                        fn_param_tys.insert(format!("{prefix}::{}", decl.name.name), params);
                    }
                    if nearest && let Some(target) = detect_trivial_wrapper(decl) {
                        wrappers.insert(decl.name.name.clone(), target);
                    }
                    // The user-function inliner is a performance optimization
                    // for `gos` / `gos build` / `gos bench`. `gos test`
                    // loads with `enable_inlining == false` so a failed test's
                    // call-chain traceback preserves every intermediate frame.
                    let inlinable = if enable_inlining {
                        crate::compile::detect_inlinable_fn(decl, &tcx)
                    } else {
                        None
                    };
                    // A function compiled per instantiation is reached through
                    // its instance chunk; inlining its body at a call site
                    // would lose which instantiation the call names.
                    if nearest
                        && let Some(info) = inlinable
                        && !self
                            .param_dispatch
                            .dependent_names
                            .contains(&decl.name.name)
                    {
                        inline_fns.insert(decl.name.name.clone(), info);
                    }
                }
                HirItemKind::Impl(decl) => {
                    for method in &decl.methods {
                        let params: Vec<Ty> = method.params.iter().map(|p| p.ty).collect();
                        // A method is reached by its declaring type, so it is
                        // filed under that type alone. The bare and
                        // module-prefixed spellings are what a free function
                        // of the same name owns, and a call written
                        // `run(dir)` reads its parameters from here: a
                        // receiver filed there types the first argument as
                        // the receiver, which lands a `&mut` cell where the
                        // function declared a value.
                        if let Some(type_name) = &decl.self_name {
                            let qualified = format!("{}::{}", type_name.name, method.name.name);
                            fn_param_tys.insert(qualified.clone(), params.clone());
                            if let Some(prefix) = &module_prefix {
                                fn_param_tys.insert(format!("{prefix}::{qualified}"), params);
                            }
                        }
                    }
                }
                HirItemKind::Trait(decl) => {
                    for method in &decl.methods {
                        let params: Vec<Ty> = method.params.iter().map(|p| p.ty).collect();
                        fn_param_tys.insert(method.name.name.clone(), params.clone());
                        if let Some(prefix) = &module_prefix {
                            fn_param_tys.insert(format!("{prefix}::{}", method.name.name), params);
                        }
                    }
                }
                _ => {}
            }
        }
        for (bare, identity) in &bare_struct_names {
            let Some(identity) = identity else { continue };
            if let Some(layout) = name_layouts.get(identity).cloned() {
                name_layouts.entry(bare.clone()).or_insert(layout);
            }
            if let Some(fields) = uint_fields.get(identity).cloned() {
                uint_fields.entry(bare.clone()).or_insert(fields);
            }
        }
        for (name, layout) in variant_layouts {
            if let Some(names) = layout {
                name_layouts.entry(name).or_insert(names);
            }
        }
        crate::builtins::set_struct_layouts(name_layouts);
        // Variant-to-enum table, so a method call on an enum receiver can be
        // qualified by the enum that declares it. Without this the receiver
        // names only its variant and the call cannot be resolved by type.
        let mut variant_owners: Vec<(String, String)> = Vec::new();
        // Declaration position of each variant, which is the rank ordering
        // compares two values of one enum by.
        let mut variant_ranks: Vec<(String, i64)> = Vec::new();
        for item in &program.items {
            if let HirItemKind::Adt(adt) = &item.kind {
                if let gossamer_hir::HirAdtKind::Enum(variants) = &adt.kind {
                    for (rank, variant) in variants.iter().enumerate() {
                        variant_owners.push((variant.name.name.clone(), adt.name.name.clone()));
                        variant_ranks
                            .push((variant.name.name.clone(), i64::try_from(rank).unwrap_or(0)));
                    }
                }
            }
        }
        crate::builtins::set_variant_owners(&variant_owners);
        crate::builtins::set_variant_ranks(&variant_ranks);
        crate::builtins::set_struct_uint_fields(uint_fields);
        // Qualified names of every user `&mut self` method, so a call on
        // a place receiver routes through the write-back cell protocol
        // and the receiver's mutation persists (the `for x in <custom
        // iterator>` / stateful-method mechanism). See
        // `compile::collect_mut_self_methods`.
        let method_muts = crate::compile::collect_mut_self_methods(program);
        self.cell_variants = crate::compile::lends_captured_places(program, &method_muts);
        let impl_methods = crate::compile::collect_impl_method_names(program);
        self.free_fn_names = Arc::new(
            program
                .items
                .iter()
                .filter_map(|item| match &item.kind {
                    HirItemKind::Fn(decl) => Some(decl.name.name.clone()),
                    _ => None,
                })
                .collect(),
        );
        // Names of `static mut` items. The compiler lowers an
        // assignment rooted at one of these into an `Op::StoreStatic`
        // against the shared `Global::MutStatic` cell.
        let mut_statics = crate::compile::collect_mut_statics(program, &tcx);
        // (Previously: a per-program JSON struct-schema registry was
        // built here so the VM tier could intercept
        // `<Type>::from_json` calls. 0.7.0 replaces that with
        // compile-time codegen in `gossamer-parse::autoderive`; the
        // synthesized methods are real Gossamer code and need no
        // VM-side bookkeeping.)
        //
        // Pre-evaluated values for `const` items (and immutable `static`s),
        // keyed by resolver `DefId`. A path that resolves to one of these
        // inlines as a `LoadConst` instead of a string-keyed `LoadGlobal`
        // lookup. DefId keys preserve lexical scope for same-named nested
        // consts.
        let mut module_consts = crate::compile::ConstValues::new();

        for instance in &self.param_dispatch.instances {
            if let Some(params) = fn_param_tys.get(&instance.base_name).cloned() {
                fn_param_tys.insert(instance.global.clone(), params);
            }
        }

        // Pass A: register ADT constructors so const/static initializers
        // and function bodies can resolve enum variants.
        for item in &program.items {
            if matches!(&item.kind, HirItemKind::Adt(_)) {
                self.load_item(
                    item,
                    &tcx,
                    &def_layouts,
                    &wrappers,
                    &inline_fns,
                    &fn_param_shareable,
                    &fn_param_tys,
                    &module_consts,
                    &method_muts,
                    &impl_methods,
                    &mut_statics,
                )?;
            }
        }

        let mut deferred_initializers: Vec<&HirItem> = Vec::new();
        // Pass B: evaluate every `const`/`static` initializer on the VM.
        // Each initializer compiles to a synthetic nullary chunk and runs
        // through `apply`; the resulting value registers in `globals`. A
        // `static mut` gets a shared `Global::MutStatic` cell so writes
        // from `Op::StoreStatic` persist and are observable. Immutable
        // consts/statics also feed `module_consts` for the inline path -
        // mutable statics are deliberately excluded: their reads flow
        // through `LoadGlobal` to the live cell so every store is seen.
        for item in &program.items {
            let module_prefix = if item.module_path.is_empty() {
                None
            } else {
                Some(item.module_path.join("::"))
            };
            match &item.kind {
                HirItemKind::Const(decl) => {
                    self.collect_nested_const_values_in_expr(
                        &decl.value,
                        &tcx,
                        &def_layouts,
                        &wrappers,
                        &inline_fns,
                        &fn_param_shareable,
                        &fn_param_tys,
                        &mut module_consts,
                        &method_muts,
                        &impl_methods,
                        &mut_statics,
                    )?;
                    let value = match self.eval_initializer(
                        &decl.value,
                        &tcx,
                        &def_layouts,
                        &wrappers,
                        &inline_fns,
                        &fn_param_shareable,
                        &fn_param_tys,
                        &module_consts,
                        &method_muts,
                        &impl_methods,
                        &mut_statics,
                    ) {
                        Ok(value) => value,
                        // While collecting comptime folds, functions are
                        // not yet loaded (pass C), so an initializer that
                        // calls a non-inlinable function cannot evaluate
                        // here. It is tried again once they are, so a
                        // comptime region that reads the const finds it.
                        Err(_) if self.collect_comptime.get() => {
                            deferred_initializers.push(item);
                            continue;
                        }
                        // Functions load in pass C, so an initializer that
                        // calls one the compiler does not inline evaluates
                        // after it, and readers reach the value by name.
                        Err(RuntimeError::UnresolvedName(_)) => {
                            deferred_initializers.push(item);
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    self.register_item_value(
                        module_prefix.as_deref(),
                        &decl.name.name,
                        Global::Value(value.clone()),
                    );
                    if let Some(def) = item.def {
                        module_consts.insert(def, value);
                    }
                }
                HirItemKind::Static(decl) => {
                    self.collect_nested_const_values_in_expr(
                        &decl.value,
                        &tcx,
                        &def_layouts,
                        &wrappers,
                        &inline_fns,
                        &fn_param_shareable,
                        &fn_param_tys,
                        &mut module_consts,
                        &method_muts,
                        &impl_methods,
                        &mut_statics,
                    )?;
                    let value = match self.eval_initializer(
                        &decl.value,
                        &tcx,
                        &def_layouts,
                        &wrappers,
                        &inline_fns,
                        &fn_param_shareable,
                        &fn_param_tys,
                        &module_consts,
                        &method_muts,
                        &impl_methods,
                        &mut_statics,
                    ) {
                        Ok(value) => value,
                        Err(_) if self.collect_comptime.get() => {
                            deferred_initializers.push(item);
                            continue;
                        }
                        Err(RuntimeError::UnresolvedName(_)) => {
                            deferred_initializers.push(item);
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    let global =
                        if decl.mutable || !crate::compile::static_ty_is_scalar(&tcx, decl.ty) {
                            // A shared cell, so `__gos_static_init`'s
                            // entry-time write and every later read land on
                            // the one value - a handle (an atomic, a mutex)
                            // must name the same object for the whole run.
                            Global::MutStatic(Arc::new(static_cell::StaticCell::new(
                                value.clone(),
                                item.def,
                                jit_backend::shared_static_class(&tcx, decl.ty),
                            )))
                        } else {
                            Global::Value(value.clone())
                        };
                    self.register_item_value(
                        None,
                        &crate::compile::static_global_name(&item.module_path, &decl.name.name),
                        global.clone(),
                    );
                    self.register_item_value(module_prefix.as_deref(), &decl.name.name, global);
                    if !decl.mutable && crate::compile::static_ty_is_scalar(&tcx, decl.ty) {
                        if let Some(def) = item.def {
                            module_consts.insert(def, value);
                        }
                    }
                }
                _ => {}
            }
        }

        for item in &program.items {
            self.collect_nested_const_values_in_item(
                item,
                &tcx,
                &def_layouts,
                &wrappers,
                &inline_fns,
                &fn_param_shareable,
                &fn_param_tys,
                &mut module_consts,
                &method_muts,
                &impl_methods,
                &mut_statics,
            )?;
        }
        deferred_initializers.extend(nested_const_items(program).into_iter().filter(|item| {
            item.def
                .is_some_and(|def| module_consts.deferred_global(def).is_some())
        }));

        // Pass C: compile and register every function / impl / trait
        // method, inlining the const values gathered in pass B.
        for item in &program.items {
            if matches!(
                &item.kind,
                HirItemKind::Fn(_) | HirItemKind::Impl(_) | HirItemKind::Trait(_)
            ) {
                self.load_item(
                    item,
                    &tcx,
                    &def_layouts,
                    &wrappers,
                    &inline_fns,
                    &fn_param_shareable,
                    &fn_param_tys,
                    &module_consts,
                    &method_muts,
                    &impl_methods,
                    &mut_statics,
                )?;
            }
        }
        // Pass C': one chunk per instantiation of a function whose body
        // reaches a trait function through a type parameter, registered under
        // the global name its call sites were pointed at.
        let dispatch = Arc::clone(&self.param_dispatch);
        for instance in &dispatch.instances {
            let Some(decl) =
                program
                    .items
                    .iter()
                    .find_map(|item| match (&item.kind, &instance.callable) {
                        (HirItemKind::Fn(decl), crate::compile::Callable::Free(def))
                            if item.def == Some(*def) =>
                        {
                            Some(decl)
                        }
                        (HirItemKind::Impl(decl), crate::compile::Callable::Method(qualified)) => {
                            let self_name = decl.self_name.as_ref()?;
                            decl.methods.iter().find(|method| {
                                format!("{}::{}", self_name.name, method.name.name) == *qualified
                            })
                        }
                        _ => None,
                    })
            else {
                continue;
            };
            let mut compiled = decl.clone();
            compiled.name = gossamer_ast::Ident::new(instance.global.clone());
            let source_map = self.diagnostic_source_map();
            let cov_map = self.coverage_source_map();
            let chunk = compile_fn(
                &compiled,
                &tcx,
                &def_layouts,
                &wrappers,
                &inline_fns,
                &fn_param_shareable,
                &fn_param_tys,
                &module_consts,
                &method_muts,
                &impl_methods,
                &mut_statics,
                source_map.as_deref(),
                cov_map.as_deref(),
                Some((&dispatch, instance.global.as_str())),
                self.cell_variants,
            )?;
            validate_chunk_for_execution(&chunk)?;
            self.bump_globals_generation();
            let globals = Arc::make_mut(&mut self.globals);
            globals.insert(
                crate::value::intern_type_name(&instance.global),
                Global::Fn(chunk.into_shared()),
            );
        }
        // Pass C'': the initializers pass B deferred, now that every function
        // is registered. One may read another deferred item, so each round
        // evaluates what it can until a round makes no progress.
        while !deferred_initializers.is_empty() {
            let round_len = deferred_initializers.len();
            let mut pending = Vec::new();
            let mut last_err = None;
            for item in std::mem::take(&mut deferred_initializers) {
                let (name, value_expr, mutable, ty) = match &item.kind {
                    HirItemKind::Const(decl) => (&decl.name.name, &decl.value, false, decl.ty),
                    // A static lands here only when its early evaluation
                    // failed (an initializer that references an item
                    // declared later), so nothing is registered under its
                    // name yet and this pass is the first writer. The same
                    // predicate pass B applies: a non-scalar static shares
                    // the cell the `__gos_static_init` prologue writes.
                    HirItemKind::Static(decl) => {
                        (&decl.name.name, &decl.value, decl.mutable, decl.ty)
                    }
                    _ => continue,
                };
                match self.eval_initializer(
                    value_expr,
                    &tcx,
                    &def_layouts,
                    &wrappers,
                    &inline_fns,
                    &fn_param_shareable,
                    &fn_param_tys,
                    &module_consts,
                    &method_muts,
                    &impl_methods,
                    &mut_statics,
                ) {
                    Ok(value) => {
                        let module_prefix = if item.module_path.is_empty() {
                            None
                        } else {
                            Some(item.module_path.join("::"))
                        };
                        let global = if mutable || !crate::compile::static_ty_is_scalar(&tcx, ty) {
                            Global::MutStatic(Arc::new(static_cell::StaticCell::new(
                                value,
                                item.def,
                                jit_backend::shared_static_class(&tcx, ty),
                            )))
                        } else {
                            Global::Value(value)
                        };
                        match item.def.and_then(|def| module_consts.deferred_global(def)) {
                            Some(scoped) => self.register_item_value(None, scoped, global),
                            None => {
                                let own =
                                    crate::compile::static_global_name(&item.module_path, name);
                                self.register_item_value(None, &own, global.clone());
                                self.register_item_value(module_prefix.as_deref(), name, global);
                            }
                        }
                    }
                    Err(err @ RuntimeError::UnresolvedName(_)) => {
                        last_err = Some(err);
                        pending.push(item);
                    }
                    // A comptime fold reads only what compile time can know;
                    // an initializer that needs the running program is left
                    // for it, and a region that reads one reports that.
                    Err(_) if self.collect_comptime.get() => {}
                    Err(err) => return Err(err),
                }
            }
            if let Some(err) = last_err
                && pending.len() == round_len
            {
                if self.collect_comptime.get() {
                    break;
                }
                return Err(err);
            }
            deferred_initializers = pending;
        }
        // Pass D: comptime folding. When enabled, evaluate every
        // `comptime { ... }` block and `comptime fn` call now that
        // every function and const is compiled, recording each result
        // span -> value so the CLI can splice the literal back into the
        // source. Gated so normal runs never pay the walk.
        if self.collect_comptime.get() {
            let comptime_info = crate::comptime::ComptimeInfo::collect(program);
            let regions = crate::comptime::collect_regions(program, &comptime_info);
            let mut folds = Vec::with_capacity(regions.len());
            let origins = self.comptime_origins.borrow().clone();
            for region in regions {
                // A region written in a bundled file - a dependency's - reads
                // and is confined relative to that file, not the entry.
                let start = region.span.start;
                let origin = origins
                    .iter()
                    .rev()
                    .find(|(lo, hi, _, _)| start >= *lo && start < *hi);
                let (file, project) = match origin {
                    Some((_, _, path, project)) => (Some(path.as_str()), project.clone()),
                    None => (None, None),
                };
                let _anchor = file.map(gossamer_runtime::comptime_paths::Anchored::at_source);
                // Confinement is the project that owns the region, not the
                // one the build started in: a region in a vendored dependency
                // may read its own project and never the consumer that
                // vendored it. A region with no manifest above its origin
                // keeps its file's directory.
                let _confined = match project {
                    Some(root) => Some(gossamer_runtime::comptime_policy::Confined::at_root(
                        PathBuf::from(root),
                    )),
                    None => file.map(gossamer_runtime::comptime_policy::Confined::at_source),
                };
                let outcome = self
                    .eval_initializer(
                        region.expr,
                        &tcx,
                        &def_layouts,
                        &wrappers,
                        &inline_fns,
                        &fn_param_shareable,
                        &fn_param_tys,
                        &module_consts,
                        &method_muts,
                        &impl_methods,
                        &mut_statics,
                    )
                    .map_err(|err| err.to_string());
                folds.push((region.span, region.raw, outcome));
            }
            *self.comptime_folds.borrow_mut() = folds;
        }

        // Tier D2 - deferred JIT. Lower MIR up front so the
        // tier-up trigger (in `apply`) can dispatch a compile via
        // `&self`, but don't compile yet: short-running programs never
        // trip the per-chunk hot counter and skip the cranelift cost
        // entirely.
        // `--no-jit` / `GOS_JIT=0` skips the MIR lower too.
        //
        // Scripts with no possible user-body call graph skip MIR lowering.
        // The conservative HIR gate includes methods and mutual calls; the
        // canonical MIR pass makes the final recursive-SCC decision.
        // Coverage runs stay on the bytecode path: the cranelift JIT
        // lowers from MIR and never sees the `Op::CovHit` markers, so a
        // promoted function would silently stop recording line hits.
        // A comptime fold evaluates its regions during this load and discards
        // the VM, so nothing it loads is ever entered again to tier up.
        if jit_call::jit_enabled()
            && !self.collect_comptime.get()
            && (jit_backend::promotes_every_body() || has_jit_eligible_fn(program))
            && !self.coverage_active()
        {
            let roots = self.entry_points.borrow().clone();
            self.jit_droppable
                .set(!program_has_spawn_sites(&self.globals));
            let program = program.clone();
            let source_map = self.source_map.clone();
            // Every chunk is compiled by now, so the JIT takes the type
            // context itself rather than a copy of it.
            let prepared = {
                let _threads = gossamer_mir::compile_threads::hold();
                prepare_jit(program, tcx, &roots, source_map)
            };
            self.adopt_prepared_jit(&prepared);
        } else {
            self.jit.write().compiled = JitCompileState::Failed;
            // No JIT snapshot to retain. Every chunk compiled against the
            // borrowed `&tcx` during the passes above, so the owned `tcx`
            // is no longer needed and drops here.
        }
        // End-of-load compaction: every item is registered, so the
        // overlay HashMap has reached its steady-state size. Release
        // hashbrown's growth-by-doubling slack.
        if let Some(globals) = Arc::get_mut(&mut self.globals) {
            globals.shrink_to_fit();
        }
        Ok(())
    }

    /// Compiles the saved MIR through cranelift and fills the JIT
    /// override map. Called the first time any chunk's tier-up
    /// counter trips. The state machine on `JitState::compiled`
    /// short-circuits concurrent goroutine trips so `compile_to_jit`
    /// runs at most once per `Arc<RwLock<JitState>>`. Failures
    /// transition to `Failed` and stay there - no observable
    /// behaviour change for the bytecode path.
    /// Takes on a prepared promotion snapshot.
    pub(crate) fn adopt_prepared_jit(&self, prepared: &PreparedJit) {
        match prepared {
            PreparedJit::Nothing { collect } => {
                self.jit.write().compiled = JitCompileState::Failed;
                *self.jit_eager_names.borrow_mut() = Arc::new(std::collections::HashSet::new());
                if *collect {
                    gossamer_runtime::collect_process_allocator(true);
                }
            }
            PreparedJit::Ready(ready) => {
                self.jit_counters
                    .retained_preparation_bytes(ready.preparation_bytes);
                *self.jit_eager_names.borrow_mut() = Arc::clone(&ready.eager_names);
                *self.jit_cache_key.borrow_mut() = Some(Arc::clone(&ready.cache_key));
                *self.enum_shape_defs.borrow_mut() = Some(Arc::clone(&ready.enum_shapes));
                *self.enum_shape_handles.borrow_mut() = Some(Arc::clone(&ready.enum_shape_handles));
                *self.struct_shape_defs.borrow_mut() = Some(Arc::clone(&ready.struct_shapes));
                *self.struct_shape_handles.borrow_mut() =
                    Some(Arc::clone(&ready.struct_shape_handles));
                self.jit_source_locations
                    .borrow_mut()
                    .clone_from(&ready.source_locations);
                *self.mir_bodies.borrow_mut() = Some(Arc::clone(&ready.bodies));
                *self.tcx_snapshot.borrow_mut() = Some(Arc::clone(&ready.tcx));
                let mut state = self.jit.write();
                if state.compiled == JitCompileState::Unprepared {
                    state.compiled = JitCompileState::Pending;
                }
            }
        }
    }

    pub(crate) fn try_compile_jit_lazy(&self, _trigger: &str) {
        // Fast read-only check first: avoids exclusive locks once
        // the compile has settled (Done / Failed). The hot
        // counter at the call site already got us here, so the
        // common case after the first goroutine wins is `Done`.
        {
            let state = self.jit.read();
            if matches!(
                state.compiled,
                JitCompileState::Done
                    | JitCompileState::InProgress
                    | JitCompileState::Failed
                    | JitCompileState::Unprepared
            ) {
                return;
            }
        }
        // Take an exclusive lock to flip Pending → InProgress.
        {
            let mut state = self.jit.write();
            if state.compiled != JitCompileState::Pending {
                return;
            }
            if let Some((rss_bytes, cap_bytes)) = jit_rss_sample_and_cap() {
                self.jit_counters.observed_rss(rss_bytes);
                if rss_bytes >= cap_bytes {
                    state.compiled = JitCompileState::Failed;
                    self.jit_counters.ram_skipped_compile(rss_bytes);
                    if jit_call::jit_trace() {
                        eprintln!(
                            "jit: skip compile at rss={rss_bytes} bytes cap={cap_bytes} bytes"
                        );
                    }
                    drop(state);
                    self.release_terminal_jit_snapshot();
                    return;
                }
            }
            state.compiled = JitCompileState::InProgress;
        }
        if !jit_call::jit_enabled() {
            self.jit.write().compiled = JitCompileState::Failed;
            self.release_terminal_jit_snapshot();
            return;
        }
        // Move compiler-only snapshots out before constructing Cranelift.
        // Spawn-free programs normally have unique Arcs and transfer the
        // underlying allocations without cloning. A spawned child may still
        // share them, in which case cloning is the required isolation path.
        let Some(bodies) = self.mir_bodies.borrow_mut().take() else {
            self.jit.write().compiled = JitCompileState::Failed;
            self.release_terminal_jit_snapshot();
            return;
        };
        let Some(tcx) = self.tcx_snapshot.borrow_mut().take() else {
            self.jit.write().compiled = JitCompileState::Failed;
            self.release_terminal_jit_snapshot();
            return;
        };
        let mut bodies = Arc::try_unwrap(bodies).unwrap_or_else(|shared| (*shared).clone());
        let trace = jit_call::jit_trace();
        let started = gossamer_runtime::platform::Instant::now();
        if let Some(rss_bytes) = current_process_rss_bytes() {
            self.jit_counters.observed_rss(rss_bytes);
            profile_jit_rss("before_compile", rss_bytes);
        }
        let empty = std::collections::HashMap::new();
        let shape_defs_arc = self.enum_shape_defs.borrow_mut().take();
        let shape_defs: &std::collections::HashMap<u32, u32> =
            shape_defs_arc.as_deref().unwrap_or(&empty);
        let no_struct_shapes = std::collections::HashMap::new();
        let struct_shape_defs_arc = self.struct_shape_defs.borrow_mut().take();
        let struct_shape_defs: &std::collections::HashMap<Ty, u32> = struct_shape_defs_arc
            .as_deref()
            .unwrap_or(&no_struct_shapes);
        let cache_key = self.jit_cache_key.borrow_mut().take();
        // The JIT state is currently one-shot: after a successful compile it is
        // Done, and later hot bodies will not request another artifact. Compile
        // the whole admitted set from the first trigger so one small helper
        // cannot starve unrelated hot loops for the rest of the process.
        // Statics interpreted code has written hold VM values compiled code
        // cannot read, so their accessors stay interpreted.
        let vm_statics: std::collections::HashSet<String> = self
            .globals
            .values()
            .filter_map(|global| match global {
                Global::MutStatic(cell) if cell.written() => cell.symbol().map(str::to_string),
                _ => None,
            })
            .collect();
        let selected = jit_backend::jit_compile_body_names_with_vm_statics(
            &bodies,
            &tcx,
            shape_defs,
            struct_shape_defs,
            &vm_statics,
        );
        let entry_names = jit_backend::jit_entry_body_names_with_admitted(&bodies, &tcx, &selected);
        bodies.retain(|body| selected.contains(body.name.as_str()));
        if bodies.is_empty() {
            if trace {
                eprintln!(
                    "jit: no body admitted at the first tier-up ({} statics written by bytecode)",
                    vm_statics.len()
                );
            }
            self.jit.write().compiled = JitCompileState::Failed;
            self.release_terminal_jit_snapshot();
            return;
        }
        if !jit_mir_fits_pre_admission_budget(&bodies) {
            if trace {
                eprintln!("jit: admitted MIR exceeds the pre-admission budget");
            }
            self.jit_counters.pre_admission_skipped_compile();
            self.jit.write().compiled = JitCompileState::Failed;
            self.release_terminal_jit_snapshot();
            return;
        }
        if self.jit_droppable.get() {
            *self.jit_eager_names.borrow_mut() = Arc::new(std::collections::HashSet::new());
            self.jit_counters.snapshots_released();
        }
        if let Some(cache_key) = cache_key.as_deref()
            && let Some(artifact) = thread_jit_artifact(cache_key)
        {
            if self.jit_artifact_fits_code_cap(&artifact) {
                self.jit_counters.artifact_reused();
                self.install_jit_artifact(artifact, &entry_names);
            } else {
                self.jit.write().compiled = JitCompileState::Failed;
                self.jit_counters.code_size_skipped_compile();
            }
            self.release_terminal_jit_snapshot();
            return;
        }

        self.jit_counters.compile_started();
        let compile_threads = gossamer_mir::compile_threads::hold();
        let artifact_result = jit_backend::compile_to_jit_for_promotion_owned(
            bodies,
            &tcx,
            shape_defs,
            struct_shape_defs,
            &vm_statics,
            &|symbol, default| {
                self.globals
                    .values()
                    .find_map(|global| match global {
                        Global::MutStatic(cell) if cell.symbol() == Some(symbol) => Some(cell),
                        _ => None,
                    })
                    .map(|cell| cell.storage(default))
            },
        );
        drop(compile_threads);
        let elapsed = started.elapsed();
        self.jit_counters.compile_finished(elapsed);
        if let Some(rss_bytes) = current_process_rss_bytes() {
            self.jit_counters.observed_rss(rss_bytes);
        }
        let artifact = match artifact_result {
            Ok(art) => art,
            Err(err) => {
                if trace {
                    eprintln!("jit: compile_to_jit_for_promotion failed: {err}");
                }
                self.jit.write().compiled = JitCompileState::Failed;
                self.release_terminal_jit_snapshot();
                return;
            }
        };
        if let Some(rss_bytes) = current_process_rss_bytes() {
            profile_jit_rss("after_module_drop", rss_bytes);
        }
        let compile_ms = elapsed.as_millis();
        if trace {
            eprintln!(
                "jit: compiled {} functions ({} native bytes) in {compile_ms} ms",
                artifact.functions.len(),
                artifact.code_bytes
            );
        }
        if artifact.functions.is_empty() {
            self.jit.write().compiled = JitCompileState::Failed;
            self.release_terminal_jit_snapshot();
            return;
        }
        let emitted_code_bytes = artifact.code_bytes;
        let artifact = Rc::new(artifact);
        if !self.jit_artifact_fits_code_cap(&artifact) {
            self.jit.write().compiled = JitCompileState::Failed;
            self.jit_counters.code_size_skipped_compile();
            self.release_terminal_jit_snapshot();
            return;
        }
        if artifact.cacheable
            && let Some(cache_key) = cache_key
        {
            cache_thread_jit_artifact(cache_key, &artifact);
        }
        if self.install_jit_artifact(artifact, &entry_names) > 0 {
            self.jit_counters.compile_succeeded();
            self.jit_counters.emitted_code_bytes(emitted_code_bytes);
        } else {
            self.jit_counters.artifact_discarded();
        }
        self.release_terminal_jit_snapshot();
        gossamer_runtime::collect_process_allocator(true);
    }

    /// Installs callable entries from an immutable artifact. The artifact is
    /// held by this VM before its raw entry pointers become reachable through
    /// `chunk_overrides`, so a cache eviction can never invalidate a dispatch.
    fn install_jit_artifact(
        &self,
        artifact: Rc<JitArtifact>,
        entry_names: &std::collections::HashSet<String>,
    ) -> usize {
        let trace = jit_call::jit_trace();
        let only = jit_filter("GOS_JIT_ONLY");
        let skip = jit_filter("GOS_JIT_SKIP");
        let mut state = self.jit.write();
        let mut installed_count = 0usize;
        for (name, jit_fn) in &artifact.functions {
            if !entry_names.contains(name.as_ref()) {
                continue;
            }
            if only
                .as_ref()
                .is_some_and(|names| !names.contains(name.as_ref()))
                || skip
                    .as_ref()
                    .is_some_and(|names| names.contains(name.as_ref()))
            {
                continue;
            }
            let Some(Global::Fn(chunk)) = self.lookup_global_ref(name.as_ref()) else {
                continue;
            };
            if trace {
                eprintln!("jit: promote {name}");
            }
            #[allow(
                clippy::arc_with_non_send_sync,
                reason = "JitFn is immutable but intentionally not Send/Sync; artifacts are cached per thread"
            )]
            let jit_arc = Arc::clone(jit_fn);
            state
                .chunk_overrides
                .insert(Arc::as_ptr(chunk) as usize, jit_arc);
            installed_count = installed_count.saturating_add(1);
        }
        let installed = installed_count > 0;
        if installed {
            self.jit_override_count
                .store(state.chunk_overrides.len(), Ordering::Release);
            state.artifact = Some(artifact);
            state.compiled = JitCompileState::Done;
        } else {
            state.compiled = JitCompileState::Failed;
        }
        drop(state);
        self.jit_counters.promoted_functions(installed_count);
        if std::env::var("GOS_JIT_STATS").is_ok_and(|value| value == "1") {
            eprintln!("gos-jit-stats: compiled={installed_count}");
        }
        for chunk_state in self.chunk_state_map.borrow().values() {
            *chunk_state.jit_resolve.borrow_mut() = crate::vm::JitResolve::Unresolved;
        }
        installed_count
    }

    /// Enforces an opt-in per-VM cap on retained native code. The cap is
    /// checked for both fresh and cached artifacts, so a cache hit cannot
    /// bypass a caller's memory budget. `0` and malformed values disable it.
    fn jit_artifact_fits_code_cap(&self, artifact: &JitArtifact) -> bool {
        let Some(cap) = jit_code_bytes_cap() else {
            return true;
        };
        self.jit_counters
            .emitted_code_bytes
            .get()
            .saturating_add(artifact.code_bytes)
            <= cap
    }

    /// A terminal tier-up result has no future use for compiler snapshots in
    /// spawn-free programs, including RAM skips and compilation failures.
    fn release_terminal_jit_snapshot(&self) {
        if self.jit_droppable.get() {
            self.release_deferred_jit_snapshots();
        }
    }

    /// Evaluates a `const`/`static` initializer by compiling `expr` into
    /// a synthetic nullary chunk and running it on the VM. `module_consts`
    /// lets the initializer inline any earlier const it references.
    fn eval_initializer(
        &self,
        expr: &gossamer_hir::HirExpr,
        tcx: &TyCtxt,
        layouts: &HashMap<gossamer_resolve::DefId, Vec<String>>,
        wrappers: &HashMap<String, Vec<String>>,
        inline_fns: &crate::compile::InlinableFns,
        fn_param_shareable: &crate::compile::FnParamShareable,
        fn_param_tys: &crate::compile::FnParamTypes,
        module_consts: &crate::compile::ConstValues,
        method_muts: &crate::compile::MutSelfMethods,
        impl_methods: &crate::compile::ImplMethodNames,
        mut_statics: &crate::compile::MutStatics,
    ) -> RuntimeResult<Value> {
        let source_map = self.diagnostic_source_map();
        let cov_map = self.coverage_source_map();
        let chunk = Arc::new(crate::compile::compile_initializer(
            expr,
            tcx,
            layouts,
            wrappers,
            inline_fns,
            fn_param_shareable,
            fn_param_tys,
            module_consts,
            method_muts,
            impl_methods,
            mut_statics,
            source_map.as_deref(),
            cov_map.as_deref(),
        )?);
        validate_chunk_for_execution(&chunk)?;
        // Run with a fresh, local `ChunkState` rather than the
        // address-keyed `chunk_state_for` cache. An initializer chunk is
        // dropped as soon as it returns, so caching its heap address
        // would alias a later real chunk allocated at the same slot.
        let jit_disabled = !jit_call::jit_enabled();
        // A one-shot initializer chunk is dropped as soon as it returns, so
        // there is never a second call to amortize a compile - keep it on
        // the bytecode path regardless of shape.
        let state = ChunkState::new(
            chunk.call_cache_count,
            chunk.arith_cache_count,
            chunk.field_cache_count,
            chunk.instrs.len(),
            jit_disabled,
            false,
        );
        self.run_local(Arc::clone(&chunk), &state, Vec::new())
    }

    fn collect_nested_const_values_in_item(
        &self,
        item: &HirItem,
        tcx: &TyCtxt,
        layouts: &HashMap<gossamer_resolve::DefId, Vec<String>>,
        wrappers: &HashMap<String, Vec<String>>,
        inline_fns: &crate::compile::InlinableFns,
        fn_param_shareable: &crate::compile::FnParamShareable,
        fn_param_tys: &crate::compile::FnParamTypes,
        module_consts: &mut crate::compile::ConstValues,
        method_muts: &crate::compile::MutSelfMethods,
        impl_methods: &crate::compile::ImplMethodNames,
        mut_statics: &crate::compile::MutStatics,
    ) -> RuntimeResult<()> {
        match &item.kind {
            HirItemKind::Fn(decl) => {
                if let Some(body) = &decl.body {
                    self.collect_nested_const_values_in_block(
                        &body.block,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
            }
            HirItemKind::Impl(decl) => {
                for method in &decl.methods {
                    if let Some(body) = &method.body {
                        self.collect_nested_const_values_in_block(
                            &body.block,
                            tcx,
                            layouts,
                            wrappers,
                            inline_fns,
                            fn_param_shareable,
                            fn_param_tys,
                            module_consts,
                            method_muts,
                            impl_methods,
                            mut_statics,
                        )?;
                    }
                }
            }
            HirItemKind::Trait(decl) => {
                for method in &decl.methods {
                    if let Some(body) = &method.body {
                        self.collect_nested_const_values_in_block(
                            &body.block,
                            tcx,
                            layouts,
                            wrappers,
                            inline_fns,
                            fn_param_shareable,
                            fn_param_tys,
                            module_consts,
                            method_muts,
                            impl_methods,
                            mut_statics,
                        )?;
                    }
                }
            }
            HirItemKind::Const(decl) => {
                self.collect_nested_const_values_in_expr(
                    &decl.value,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
            }
            HirItemKind::Static(decl) => {
                self.collect_nested_const_values_in_expr(
                    &decl.value,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
            }
            HirItemKind::Adt(_) => {}
        }
        Ok(())
    }

    fn collect_const_item_value(
        &self,
        item: &HirItem,
        decl: &gossamer_hir::HirConst,
        tcx: &TyCtxt,
        layouts: &HashMap<gossamer_resolve::DefId, Vec<String>>,
        wrappers: &HashMap<String, Vec<String>>,
        inline_fns: &crate::compile::InlinableFns,
        fn_param_shareable: &crate::compile::FnParamShareable,
        fn_param_tys: &crate::compile::FnParamTypes,
        module_consts: &mut crate::compile::ConstValues,
        method_muts: &crate::compile::MutSelfMethods,
        impl_methods: &crate::compile::ImplMethodNames,
        mut_statics: &crate::compile::MutStatics,
    ) -> RuntimeResult<()> {
        self.collect_nested_const_values_in_expr(
            &decl.value,
            tcx,
            layouts,
            wrappers,
            inline_fns,
            fn_param_shareable,
            fn_param_tys,
            module_consts,
            method_muts,
            impl_methods,
            mut_statics,
        )?;
        let value = match self.eval_initializer(
            &decl.value,
            tcx,
            layouts,
            wrappers,
            inline_fns,
            fn_param_shareable,
            fn_param_tys,
            module_consts,
            method_muts,
            impl_methods,
            mut_statics,
        ) {
            Ok(value) => value,
            // An initializer calling a function the compiler does not inline
            // evaluates once functions load, and reads reach it by global.
            Err(RuntimeError::UnresolvedName(_)) if item.def.is_some() => {
                if let Some(def) = item.def {
                    module_consts.defer(def, &decl.name.name);
                }
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        if let Some(def) = item.def {
            module_consts.insert(def, value);
        }
        Ok(())
    }

    fn collect_nested_const_values_in_block(
        &self,
        block: &gossamer_hir::HirBlock,
        tcx: &TyCtxt,
        layouts: &HashMap<gossamer_resolve::DefId, Vec<String>>,
        wrappers: &HashMap<String, Vec<String>>,
        inline_fns: &crate::compile::InlinableFns,
        fn_param_shareable: &crate::compile::FnParamShareable,
        fn_param_tys: &crate::compile::FnParamTypes,
        module_consts: &mut crate::compile::ConstValues,
        method_muts: &crate::compile::MutSelfMethods,
        impl_methods: &crate::compile::ImplMethodNames,
        mut_statics: &crate::compile::MutStatics,
    ) -> RuntimeResult<()> {
        for stmt in &block.stmts {
            match &stmt.kind {
                gossamer_hir::HirStmtKind::Let { init, .. } => {
                    if let Some(init) = init {
                        self.collect_nested_const_values_in_expr(
                            init,
                            tcx,
                            layouts,
                            wrappers,
                            inline_fns,
                            fn_param_shareable,
                            fn_param_tys,
                            module_consts,
                            method_muts,
                            impl_methods,
                            mut_statics,
                        )?;
                    }
                }
                gossamer_hir::HirStmtKind::Expr { expr, .. }
                | gossamer_hir::HirStmtKind::Defer(expr) => {
                    self.collect_nested_const_values_in_expr(
                        expr,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
                gossamer_hir::HirStmtKind::Item(item) => {
                    if let HirItemKind::Const(decl) = &item.kind {
                        self.collect_const_item_value(
                            item,
                            decl,
                            tcx,
                            layouts,
                            wrappers,
                            inline_fns,
                            fn_param_shareable,
                            fn_param_tys,
                            module_consts,
                            method_muts,
                            impl_methods,
                            mut_statics,
                        )?;
                    }
                }
            }
        }
        if let Some(tail) = &block.tail {
            self.collect_nested_const_values_in_expr(
                tail,
                tcx,
                layouts,
                wrappers,
                inline_fns,
                fn_param_shareable,
                fn_param_tys,
                module_consts,
                method_muts,
                impl_methods,
                mut_statics,
            )?;
        }
        Ok(())
    }

    fn collect_nested_const_values_in_expr(
        &self,
        expr: &gossamer_hir::HirExpr,
        tcx: &TyCtxt,
        layouts: &HashMap<gossamer_resolve::DefId, Vec<String>>,
        wrappers: &HashMap<String, Vec<String>>,
        inline_fns: &crate::compile::InlinableFns,
        fn_param_shareable: &crate::compile::FnParamShareable,
        fn_param_tys: &crate::compile::FnParamTypes,
        module_consts: &mut crate::compile::ConstValues,
        method_muts: &crate::compile::MutSelfMethods,
        impl_methods: &crate::compile::ImplMethodNames,
        mut_statics: &crate::compile::MutStatics,
    ) -> RuntimeResult<()> {
        use gossamer_hir::HirExprKind as K;
        match &expr.kind {
            K::Block(block) => self.collect_nested_const_values_in_block(
                block,
                tcx,
                layouts,
                wrappers,
                inline_fns,
                fn_param_shareable,
                fn_param_tys,
                module_consts,
                method_muts,
                impl_methods,
                mut_statics,
            )?,
            K::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.collect_nested_const_values_in_expr(
                    condition,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
                self.collect_nested_const_values_in_expr(
                    then_branch,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
                if let Some(else_branch) = else_branch {
                    self.collect_nested_const_values_in_expr(
                        else_branch,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
            }
            K::Loop { body, .. } => self.collect_nested_const_values_in_expr(
                body,
                tcx,
                layouts,
                wrappers,
                inline_fns,
                fn_param_shareable,
                fn_param_tys,
                module_consts,
                method_muts,
                impl_methods,
                mut_statics,
            )?,
            K::While {
                condition, body, ..
            } => {
                self.collect_nested_const_values_in_expr(
                    condition,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
                self.collect_nested_const_values_in_expr(
                    body,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
            }
            K::Match { scrutinee, arms } => {
                self.collect_nested_const_values_in_expr(
                    scrutinee,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
                for arm in arms {
                    if let Some(guard) = &arm.guard {
                        self.collect_nested_const_values_in_expr(
                            guard,
                            tcx,
                            layouts,
                            wrappers,
                            inline_fns,
                            fn_param_shareable,
                            fn_param_tys,
                            module_consts,
                            method_muts,
                            impl_methods,
                            mut_statics,
                        )?;
                    }
                    self.collect_nested_const_values_in_expr(
                        &arm.body,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
            }
            K::Closure { body, .. } => self.collect_nested_const_values_in_expr(
                body,
                tcx,
                layouts,
                wrappers,
                inline_fns,
                fn_param_shareable,
                fn_param_tys,
                module_consts,
                method_muts,
                impl_methods,
                mut_statics,
            )?,
            K::Call { callee, args } => {
                self.collect_nested_const_values_in_expr(
                    callee,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
                for arg in args {
                    self.collect_nested_const_values_in_expr(
                        arg,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
            }
            K::MethodCall { receiver, args, .. } => {
                self.collect_nested_const_values_in_expr(
                    receiver,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
                for arg in args {
                    self.collect_nested_const_values_in_expr(
                        arg,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
            }
            K::Unary { operand, .. } | K::Cast { value: operand, .. } => {
                self.collect_nested_const_values_in_expr(
                    operand,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
            }
            K::Binary { lhs, rhs, .. } => {
                self.collect_nested_const_values_in_expr(
                    lhs,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
                self.collect_nested_const_values_in_expr(
                    rhs,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
            }
            K::Assign { place, value } => {
                self.collect_nested_const_values_in_expr(
                    place,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
                self.collect_nested_const_values_in_expr(
                    value,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
            }
            K::Field { receiver, .. } | K::TupleIndex { receiver, .. } => {
                self.collect_nested_const_values_in_expr(
                    receiver,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
            }
            K::Index { base, index } => {
                self.collect_nested_const_values_in_expr(
                    base,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
                self.collect_nested_const_values_in_expr(
                    index,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
            }
            K::Tuple(elems) => {
                for elem in elems {
                    self.collect_nested_const_values_in_expr(
                        elem,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
            }
            K::Array(array) => match array {
                gossamer_hir::HirArrayExpr::List(elems) => {
                    for elem in elems {
                        self.collect_nested_const_values_in_expr(
                            elem,
                            tcx,
                            layouts,
                            wrappers,
                            inline_fns,
                            fn_param_shareable,
                            fn_param_tys,
                            module_consts,
                            method_muts,
                            impl_methods,
                            mut_statics,
                        )?;
                    }
                }
                gossamer_hir::HirArrayExpr::Repeat { value, count } => {
                    self.collect_nested_const_values_in_expr(
                        value,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                    self.collect_nested_const_values_in_expr(
                        count,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
            },
            K::Return(Some(value))
            | K::Break {
                value: Some(value), ..
            } => {
                self.collect_nested_const_values_in_expr(
                    value,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                )?;
            }
            K::Range { start, end, .. } => {
                if let Some(start) = start {
                    self.collect_nested_const_values_in_expr(
                        start,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
                if let Some(end) = end {
                    self.collect_nested_const_values_in_expr(
                        end,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
            }
            K::Select { arms } => {
                for arm in arms {
                    match &arm.op {
                        gossamer_hir::HirSelectOp::Recv { channel, .. } => {
                            self.collect_nested_const_values_in_expr(
                                channel,
                                tcx,
                                layouts,
                                wrappers,
                                inline_fns,
                                fn_param_shareable,
                                fn_param_tys,
                                module_consts,
                                method_muts,
                                impl_methods,
                                mut_statics,
                            )?;
                        }
                        gossamer_hir::HirSelectOp::Send { channel, value } => {
                            self.collect_nested_const_values_in_expr(
                                channel,
                                tcx,
                                layouts,
                                wrappers,
                                inline_fns,
                                fn_param_shareable,
                                fn_param_tys,
                                module_consts,
                                method_muts,
                                impl_methods,
                                mut_statics,
                            )?;
                            self.collect_nested_const_values_in_expr(
                                value,
                                tcx,
                                layouts,
                                wrappers,
                                inline_fns,
                                fn_param_shareable,
                                fn_param_tys,
                                module_consts,
                                method_muts,
                                impl_methods,
                                mut_statics,
                            )?;
                        }
                        gossamer_hir::HirSelectOp::Default => {}
                    }
                    self.collect_nested_const_values_in_expr(
                        &arm.body,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                    )?;
                }
            }
            K::Path { .. }
            | K::Literal(_)
            | K::LiftedClosure { .. }
            | K::Return(None)
            | K::Break { value: None, .. }
            | K::Continue { .. }
            | K::Placeholder => {}
        }
        Ok(())
    }

    /// Registers a `const`/`static` value in `globals` under both its
    /// bare name and (if the item lives in a module) its qualified name.
    /// Bumps the globals generation so any inline cache stamped against
    /// the prior map re-validates.
    fn register_item_value(&mut self, prefix: Option<&str>, name: &str, global: Global) {
        self.bump_globals_generation();
        let globals = Arc::make_mut(&mut self.globals);
        let intern = crate::value::intern_type_name;
        if let Some(prefix) = prefix {
            globals.insert(intern(&format!("{prefix}::{name}")), global.clone());
        }
        globals.insert(intern(name), global);
    }

    pub(crate) fn load_item(
        &mut self,
        item: &HirItem,
        tcx: &TyCtxt,
        layouts: &HashMap<gossamer_resolve::DefId, Vec<String>>,
        wrappers: &HashMap<String, Vec<String>>,
        inline_fns: &crate::compile::InlinableFns,
        fn_param_shareable: &crate::compile::FnParamShareable,
        fn_param_tys: &crate::compile::FnParamTypes,
        module_consts: &crate::compile::ConstValues,
        method_muts: &crate::compile::MutSelfMethods,
        impl_methods: &crate::compile::ImplMethodNames,
        mut_statics: &crate::compile::MutStatics,
    ) -> RuntimeResult<()> {
        // Resolve the coverage source map before borrowing `globals`
        // (the helper takes `&self`, which would conflict with the
        // `&mut self.globals` borrow held below). An owned `Arc` clone
        // keeps no borrow of `self` outstanding.
        let source_map = self.diagnostic_source_map();
        let cov_map = self.coverage_source_map();
        // Loading an item mutates the globals map. Bump the
        // generation so any IC slots already populated against an
        // earlier snapshot of `globals` re-validate. Today every
        // `load_item` call happens before the dispatch loop runs
        // for the current chunk, but the bump is correctness-by-
        // construction: any future op that calls `load_item` mid-
        // run still gets a valid invalidation signal.
        self.bump_globals_generation();
        // A method whose bare name matches a prelude builtin (`clone`,
        // `len`, `push`, ...) must not shadow it in the per-Vm overlay:
        // overlay entries win over the prelude, so a bare-name insert
        // would reroute every `String`/`Vec`/enum receiver - which falls
        // back to the bare name when no `Type::method` key matches - into
        // a type-specific impl that only understands its own shape.
        let prelude = Arc::clone(&self.prelude);
        let free_fns = Arc::clone(&self.free_fn_names);
        let mut bare_depth = std::mem::take(&mut self.bare_fn_depth);
        let dispatch = Arc::clone(&self.param_dispatch);
        let globals = Arc::make_mut(&mut self.globals);
        let module_prefix = if item.module_path.is_empty() {
            None
        } else {
            Some(item.module_path.join("::"))
        };
        let intern = crate::value::intern_type_name;
        match &item.kind {
            HirItemKind::Fn(decl) => {
                // The chunk's identity carries the canonical
                // `mod::name` so JIT promotion and stack traces
                // distinguish same-named functions across modules;
                // call sites reference the qualified spelling.
                let compiled: gossamer_hir::HirFn = if let Some(prefix) = &module_prefix {
                    let mut renamed = decl.clone();
                    renamed.name =
                        gossamer_ast::Ident::new(format!("{prefix}::{}", decl.name.name));
                    renamed
                } else {
                    decl.clone()
                };
                let chunk = compile_fn(
                    &compiled,
                    tcx,
                    layouts,
                    wrappers,
                    inline_fns,
                    fn_param_shareable,
                    fn_param_tys,
                    module_consts,
                    method_muts,
                    impl_methods,
                    mut_statics,
                    source_map.as_deref(),
                    cov_map.as_deref(),
                    Some((&dispatch, "")),
                    self.cell_variants,
                )?;
                validate_chunk_for_execution(&chunk)?;
                let shared = chunk.into_shared();
                if let Some(prefix) = &module_prefix {
                    let qualified = format!("{prefix}::{}", decl.name.name);
                    globals.insert(intern(&qualified), Global::Fn(shared.clone()));
                }
                // A bare call names the nearest declaration: the entry file's
                // own item before a sibling module's, which is what the
                // compiled tiers resolve one to. Depth decides, so the order
                // the modules happen to compile in does not.
                let bare = intern(&decl.name.name);
                let depth = item.module_path.len();
                let nearer = bare_depth.get(bare).is_none_or(|claimed| depth < *claimed);
                if nearer {
                    bare_depth.insert(bare, depth);
                    globals.insert(bare, Global::Fn(shared));
                }
            }
            HirItemKind::Impl(decl) => {
                for method in &decl.methods {
                    let mut chunk = compile_fn(
                        method,
                        tcx,
                        layouts,
                        wrappers,
                        inline_fns,
                        fn_param_shareable,
                        fn_param_tys,
                        module_consts,
                        method_muts,
                        impl_methods,
                        mut_statics,
                        source_map.as_deref(),
                        cov_map.as_deref(),
                        Some((&dispatch, "")),
                        self.cell_variants,
                    )?;
                    // The type's name already carries the module path an
                    // `impl` in a module names it through.
                    if let Some(type_name) = &decl.self_name {
                        chunk.trace_name = crate::value::intern_type_name(&format!(
                            "{}::{}",
                            type_name.name, method.name.name
                        ));
                    }
                    validate_chunk_for_execution(&chunk)?;
                    let shared = chunk.into_shared();
                    // A core type's own surface answers a call before any
                    // `impl` block a program writes for it, so a block that
                    // declares one of those names registers no key for it: the
                    // runtime would otherwise find the block under the very
                    // spelling it builds for the type's own method.
                    // A type the program declares has no core surface, whatever
                    // it is called.
                    let shadows_core_method = !tcx.is_program_adt(decl.self_ty)
                        && decl.self_name.as_ref().is_some_and(|type_name| {
                            gossamer_types::core_type_declares_method(
                                &type_name.name,
                                &method.name.name,
                            )
                        });
                    if let Some(type_name) = &decl.self_name
                        && !shadows_core_method
                    {
                        let qualified = format!("{}::{}", type_name.name, method.name.name);
                        globals.insert(intern(&qualified), Global::Fn(shared.clone()));
                        if let Some(prefix) = &module_prefix {
                            globals.insert(
                                intern(&format!("{prefix}::{qualified}")),
                                Global::Fn(shared.clone()),
                            );
                        }
                        // An `impl` in a module names its type through that
                        // module, while an operator's dispatch key is built
                        // from the receiver's own type name. Register the
                        // bare spelling too, so `a < b` on a type a library
                        // declares reaches the `cmp` that library wrote
                        // instead of reporting it unbound. A type whose own
                        // identity is that spelling keeps it: the insert
                        // above always wins over this fallback.
                        if let Some((_, bare)) = type_name.name.rsplit_once("::") {
                            let bare_qualified = format!("{bare}::{}", method.name.name);
                            globals
                                .entry(intern(&bare_qualified))
                                .or_insert_with(|| Global::Fn(shared.clone()));
                            if let Some(prefix) = &module_prefix {
                                globals
                                    .entry(intern(&format!("{prefix}::{bare_qualified}")))
                                    .or_insert_with(|| Global::Fn(shared.clone()));
                            }
                        }
                    }
                    if !prelude.contains_key(method.name.name.as_str())
                        && !free_fns.contains(method.name.name.as_str())
                    {
                        globals.insert(intern(&method.name.name), Global::Fn(shared));
                    }
                }
            }
            // Every impl carries its own copy of the default bodies it inherits,
            // so a trait's own copy, written against an unknown `Self`, is never
            // called, and its bare name stays free for a function of that name.
            HirItemKind::Trait(_) => {}
            // `const` / `static` items are evaluated and registered by
            // `load`'s dedicated pass (see [`Self::eval_initializer`] /
            // [`Self::register_item_value`]) before any function compiles,
            // so there is nothing to do here.
            HirItemKind::Const(_) | HirItemKind::Static(_) => {}
            HirItemKind::Adt(decl) => match &decl.kind {
                gossamer_hir::HirAdtKind::Struct(_) => {
                    let Some(def) = item.def else {
                        return Ok(());
                    };
                    if tcx.is_tuple_struct(def.local) {
                        let type_name = decl.name.name.as_str();
                        let sentinel = Value::struct_(type_name, Vec::new());
                        if let Some(prefix) = &module_prefix {
                            globals.insert(
                                intern(&format!("{prefix}::{type_name}")),
                                Global::Value(sentinel.clone()),
                            );
                        }
                        globals.insert(intern(type_name), Global::Value(sentinel));
                    }
                }
                gossamer_hir::HirAdtKind::Enum(variants) => {
                    let type_name = decl.name.name.as_str();
                    for (rank, variant) in variants.iter().enumerate() {
                        let variant_name = variant.name.name.as_str();
                        let qualified = format!("{type_name}::{variant_name}");
                        let sentinel = Value::variant_with_tag(
                            crate::value::intern_owned_variant_tag(type_name, variant_name, rank),
                            Vec::new(),
                        );
                        if let Some(prefix) = &module_prefix {
                            globals.insert(
                                intern(&format!("{prefix}::{qualified}")),
                                Global::Value(sentinel.clone()),
                            );
                        }
                        // A bare `None`, `Some`, `Ok` or `Err` is the prelude's
                        // variant; this enum's is reached through the enum.
                        if !matches!(variant_name, "None" | "Some" | "Ok" | "Err") {
                            globals.insert(intern(variant_name), Global::Value(sentinel.clone()));
                        }
                        globals.insert(intern(&qualified), Global::Value(sentinel));
                    }
                }
            },
        }
        self.bare_fn_depth = bare_depth;
        Ok(())
    }
}

/// What preparing the JIT produced: the MIR and shapes a tier-up compiles
/// from, or nothing worth compiling.
pub(crate) enum PreparedJit {
    /// No body can be promoted. `collect` asks the allocator to give back
    /// what the preparation used.
    Nothing {
        collect: bool,
    },
    Ready(Box<ReadyJit>),
}

/// The prepared promotion snapshot, shared by every `Vm` that adopts it.
pub(crate) struct ReadyJit {
    bodies: Arc<Vec<Body>>,
    tcx: Arc<TyCtxt>,
    enum_shapes: Arc<std::collections::HashMap<u32, u32>>,
    enum_shape_handles: Arc<Vec<Arc<crate::value::NativeEnumShape>>>,
    struct_shapes: Arc<std::collections::HashMap<Ty, u32>>,
    struct_shape_handles: Arc<Vec<Arc<crate::value::NativeStructShape>>>,
    eager_names: Arc<std::collections::HashSet<String>>,
    cache_key: Arc<str>,
    source_locations: Option<Arc<HashMap<gossamer_lex::Span, crate::bytecode::SourceLocation>>>,
    preparation_bytes: usize,
}

/// Lowers `program` to the optimised MIR the JIT promotes from, keeping only
/// what `roots` reach.
fn prepare_jit(
    program: HirProgram,
    tcx: TyCtxt,
    roots: &[String],
    source_map: Option<Arc<gossamer_lex::SourceMap>>,
) -> PreparedJit {
    let mut jit_tcx = tcx;
    let (mut struct_shapes, mut struct_shape_handles) =
        build_native_struct_shapes(&program, &jit_tcx, None);
    let (shapes, enum_shape_handles) = build_native_enum_shapes(&program, &jit_tcx, &struct_shapes);
    // A struct holding a fieldless enum crosses once the enum's by-index
    // shape exists, which the enum shapes are built after the struct shapes
    // they read.
    let (enum_field_shapes, enum_field_handles) =
        build_native_struct_shapes(&program, &jit_tcx, Some((&shapes, &struct_shapes)));
    if !enum_field_shapes.is_empty() {
        struct_shapes.extend(enum_field_shapes);
        struct_shape_handles = Arc::new(
            struct_shape_handles
                .iter()
                .chain(enum_field_handles.iter())
                .cloned()
                .collect(),
        );
    }
    // Lift closures exactly as the AOT pipeline does: MIR represents a
    // callable as a top-level body plus an env blob holding its
    // address, so a closure that is still an inline expression here
    // lowers to a null placeholder the native tier would call through.
    // The VM's own bytecode comes from the unlifted `program`, so the
    // rewrite happens on a private copy.
    let lifted = gossamer_hir::lift_closures(program, &mut jit_tcx);
    // The VM's enum values are heap nodes the JIT reads in place, and the VM
    // enters any compiled body with its carriers boxed.
    jit_tcx.keep_enums_on_heap();
    jit_tcx.keep_carriers_boxed_at_calls();
    let mut bodies = gossamer_mir::lower_program(&lifted, &mut jit_tcx);
    // Drop what no entry reaches before the passes that are paid per
    // body run over it. The snapshot exists to promote hot bodies, and
    // a body no entry reaches is never entered, so this changes how
    // much work the load does rather than what the program can call.
    if !roots.is_empty() {
        gossamer_mir::prune_scoped(
            &mut bodies,
            roots,
            gossamer_mir::Scope::BeforeSpecialisation,
        );
    }
    // Monomorphise before the JIT sees the bodies, exactly as the LLVM
    // AOT pipeline does. A generic function / method / struct
    // instantiated with a concrete type must reach the JIT as a
    // specialised body with concrete field and return types; left as a
    // `Param T` template, the JIT statically under-sizes a multi-slot
    // generic-struct aggregate (`Wrapper<Point>` lays out one slot
    // instead of two) and overflows its stack slot. The bytecode VM is
    // unaffected - it runs the separately-compiled chunks, not these
    // MIR bodies, which are JIT-only.
    let template_names: std::collections::HashMap<u32, String> = bodies
        .iter()
        .filter_map(|body| Some((body.def?.local, body.name.clone())))
        .collect();
    gossamer_mir::monomorphise(&lifted, &mut bodies, &mut jit_tcx);
    // A generic struct lays out per instantiation, which monomorphisation
    // has just registered, so its shapes follow it.
    let (generic_shapes, generic_handles) =
        build_generic_struct_shapes(&lifted, &jit_tcx, &struct_shapes);
    if !generic_shapes.is_empty() {
        struct_shapes.extend(generic_shapes);
        struct_shape_handles = Arc::new(
            struct_shape_handles
                .iter()
                .chain(generic_handles.iter())
                .cloned()
                .collect(),
        );
    }
    let effects = gossamer_mir::collect_program_effects(&lifted, &jit_tcx);
    drop(lifted);
    if !roots.is_empty() {
        gossamer_mir::prune_unreachable(&mut bodies, roots, &jit_tcx);
    }
    // A `Frozen` or drop-type parameter crosses as the box its record lies
    // in, which the record's shape lays out.
    let (box_shapes, box_handles) = build_box_record_shapes(&bodies, &jit_tcx, &struct_shapes);
    if !box_shapes.is_empty() {
        struct_shapes.extend(box_shapes);
        struct_shape_handles = Arc::new(
            struct_shape_handles
                .iter()
                .chain(box_handles.iter())
                .cloned()
                .collect(),
        );
    }
    // The in-process JIT's win is eliding repeated bytecode dispatch
    // inside native recursion. Gate the compile snapshot on that
    // shape so programs that cannot promote a useful body do not
    // prepare the native compiler.
    if jit_backend::has_worthy_jit_body(&bodies, &jit_tcx, &shapes, &struct_shapes) {
        // Preserve the pre-inline safety decision. Inlining an
        // unsupported aggregate-boundary callee can erase the call
        // edge that rejected its caller without making the resulting
        // aggregate ABI safe to compile.
        let pre_inline_names =
            jit_backend::jit_compile_body_names(&bodies, &jit_tcx, &shapes, &struct_shapes);
        // Keep static-mut accessors as distinct bodies. Inlining one
        // into a hot caller duplicates the accessor in MIR, after
        // which the static-consistency gate correctly rejects the
        // caller because the original body would remain on the VM's
        // separate static cell.
        if !jit_bodies_access_mut_static(&bodies) {
            gossamer_mir::inline_trivial_wrappers(&mut bodies, &jit_tcx);
            gossamer_mir::inline_small_callees(&mut bodies, &jit_tcx);
            gossamer_mir::inline_general(&mut bodies, &jit_tcx);
        }
        // Only a body admitted before inlining can be compiled, so only those
        // are optimised. The others stay in hand, inlined but otherwise as
        // lowered, for the passes that read every caller in the program.
        let (mut candidates, others): (Vec<Body>, Vec<Body>) = bodies
            .into_iter()
            .partition(|body| pre_inline_names.contains(body.name.as_str()));
        // Same post-inline cleanup the AOT pipeline runs: the
        // cranelift lowering is shared with `gos build`, so the
        // JIT must hand it the same MIR shape or the tiers can
        // diverge on constructs only one shape exercises.
        for body in &mut candidates {
            gossamer_mir::optimise_for_jit_with_effects(body, &jit_tcx, &effects);
        }
        let candidate_count = candidates.len();
        bodies = candidates;
        bodies.extend(others);
        gossamer_mir::propagate_entry_bounds(&mut bodies, &jit_tcx, &effects);
        let mut compile_names =
            jit_backend::jit_compile_body_names(&bodies, &jit_tcx, &shapes, &struct_shapes);
        compile_names.retain(|name| pre_inline_names.contains(name));
        if jit_call::jit_trace() {
            for decision in
                jit_backend::jit_promotion_report(&bodies, &jit_tcx, &shapes, &struct_shapes)
            {
                eprintln!(
                    "jit: decision body={} admitted={} reasons={}",
                    decision.name,
                    decision.admitted,
                    decision.reasons.join(","),
                );
            }
        }
        bodies.truncate(candidate_count);
        bodies.retain(|body| compile_names.contains(body.name.as_str()));
        if bodies.is_empty() {
            return PreparedJit::Nothing { collect: true };
        }
        compact_jit_bodies(&mut bodies);
        // A body the JIT already gives landing pads, for its deferred
        // expressions, releases what it owns on the way out as well. Pads
        // make every call a catching call here, so a body without a `defer`
        // keeps plain calls.
        for body in &mut bodies {
            if gossamer_mir::UnwindPads::of(body).is_some() {
                gossamer_mir::add_unwind_releases(body, &jit_tcx, true);
            }
        }
        // The same gate `gos build` runs before any native backend
        // sees MIR. A Cranelift lowering failure degrades silently to
        // bytecode, so without this a malformed body would be a
        // miscompile with no signal; refusing the whole promoted set
        // keeps the program on the tier that is always correct.
        if let Err(errors) = gossamer_mir::verify::verify_program(&bodies, &jit_tcx) {
            if jit_call::jit_trace() {
                for err in &errors {
                    eprintln!("jit: MIR invariant violation: {err:?}");
                }
            }
            return PreparedJit::Nothing { collect: false };
        }
        let preparation_bytes = jit_preparation_bytes(&bodies, &shapes, &struct_shapes);
        // Compute the eager-compile set from the post-inlining
        // bodies now, while they are still in hand: the deferred
        // compile below releases `mir_bodies` for spawn-free
        // programs, so this is the last point the set is derivable.
        // The VM runs a generic as one chunk under its source name, not
        // one per specialisation, so a loop-bearing specialisation makes
        // that chunk eager: its first call is the loop's first entry.
        let mut eager_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for name in jit_backend::jit_eager_loop_bodies(&bodies, &jit_tcx, &shapes, &struct_shapes) {
            match gossamer_mir::template_of(&name) {
                Some(gossamer_mir::Template::Function(def)) => {
                    if let Some(source) = template_names.get(&def) {
                        eager_names.insert(source.clone());
                    }
                }
                Some(gossamer_mir::Template::Method(base)) => {
                    eager_names.insert(base.to_string());
                }
                None => {}
            }
            eager_names.insert(name);
        }

        // Keep the full, collision-free compiler description rather
        // than a lossy hash: an accidental cache hit could dispatch a
        // function compiled for a different type layout. This string
        // exists only while deferred tier-up remains possible and is
        // released together with the MIR/type snapshot.
        let cache_key: Arc<str> =
            Arc::from(jit_artifact_key(&bodies, &jit_tcx, &shapes, &struct_shapes));
        let mut source_locations = None;
        if let Some(map) = source_map.as_deref() {
            let mut locations = HashMap::new();
            for body in &bodies {
                // Every position, and every call an inliner placed
                // code through, since a JIT frame names both.
                let mut spans = Vec::new();
                for block in &body.blocks {
                    let positions = block
                        .stmts
                        .iter()
                        .map(|statement| (statement.span, &statement.inlined))
                        .chain(std::iter::once((
                            block.terminator_span.unwrap_or(body.span),
                            &block.terminator_inlined,
                        )));
                    for (span, chain) in positions {
                        spans.push(span);
                        if let Some(chain) = chain {
                            spans.extend(chain.iter().map(|frame| frame.call));
                        }
                    }
                }
                for span in spans {
                    locations
                        .entry(span)
                        .or_insert_with(|| crate::compile::resolve_source_location(map, span));
                }
            }
            source_locations = Some(Arc::new(locations));
        }
        // The JIT-local type context. MIR lowering and
        // monomorphisation intern additional types, so they must not
        // mutate the `tcx` the bytecode VM compiled its chunks
        // against; otherwise an empty promotion set can still perturb
        // VM-only execution.
        PreparedJit::Ready(Box::new(ReadyJit {
            bodies: Arc::new(bodies),
            tcx: Arc::new(jit_tcx),
            enum_shapes: Arc::new(shapes),
            enum_shape_handles,
            struct_shapes: Arc::new(struct_shapes),
            struct_shape_handles,
            eager_names: Arc::new(eager_names),
            cache_key,
            source_locations,
            preparation_bytes,
        }))
    } else {
        PreparedJit::Nothing { collect: false }
    }
}

fn compact_jit_bodies(bodies: &mut Vec<Body>) {
    bodies.shrink_to_fit();
    for body in bodies {
        body.locals.shrink_to_fit();
        body.blocks.shrink_to_fit();
        for block in &mut body.blocks {
            block.stmts.shrink_to_fit();
        }
    }
}

fn jit_filter(name: &str) -> Option<std::collections::HashSet<String>> {
    let value = std::env::var(name).ok()?;
    Some(
        value
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Returns a live artifact for `key` from this OS thread. Pruning dead weak
/// entries here keeps the cache metadata bounded even when many short-lived
/// programs execute on one worker.
fn thread_jit_artifact(key: &str) -> Option<Rc<JitArtifact>> {
    THREAD_JIT_ARTIFACTS.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.retain(|entry| entry.artifact.strong_count() != 0);
        cache
            .iter()
            .find(|entry| entry.key.as_ref() == key)
            .and_then(|entry| entry.artifact.upgrade())
    })
}

/// Publishes an artifact only to the current thread. The cache itself holds a
/// `Weak`, so it coordinates reuse but never extends executable-page lifetime.
fn cache_thread_jit_artifact(key: Arc<str>, artifact: &Rc<JitArtifact>) {
    THREAD_JIT_ARTIFACTS.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.retain(|entry| {
            entry.artifact.strong_count() != 0 && entry.key.as_ref() != key.as_ref()
        });
        while cache.len() >= THREAD_JIT_ARTIFACT_CACHE_CAP {
            cache.pop_front();
        }
        cache.push_back(ThreadJitArtifact {
            key,
            artifact: Rc::downgrade(artifact),
        });
    });
}

/// SHA-256 identity for code pages produced from a compiler snapshot. The
/// formatter streams into the digest, so the VM retains a 64-byte key instead
/// of a second debug-text copy of every MIR body and type-context entry.
fn jit_artifact_key(
    bodies: &[Body],
    tcx: &TyCtxt,
    enum_shape_defs: &std::collections::HashMap<u32, u32>,
    struct_shape_defs: &std::collections::HashMap<Ty, u32>,
) -> String {
    use sha2::Digest as _;

    struct DigestWriter(sha2::Sha256);
    impl std::fmt::Write for DigestWriter {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            use sha2::Digest as _;
            self.0.update(text.as_bytes());
            Ok(())
        }
    }

    fn sorted_map<K: Ord + Copy>(map: &std::collections::HashMap<K, u32>) -> Vec<(K, u32)> {
        let mut entries: Vec<_> = map.iter().map(|(&key, &value)| (key, value)).collect();
        entries.sort_unstable();
        entries
    }

    let mut digest = DigestWriter(sha2::Sha256::new());
    use std::fmt::Write as _;
    digest.0.update(b"gossamer-jit-artifact-v2\0");
    write!(&mut digest, "bodies={bodies:?};tcx=").expect("hashing JIT MIR through fmt cannot fail");
    tcx.write_stable_snapshot(&mut digest)
        .expect("hashing JIT type context through fmt cannot fail");
    write!(
        &mut digest,
        ";enum_shapes={:?};struct_shapes={:?}",
        sorted_map(enum_shape_defs),
        sorted_map(struct_shape_defs),
    )
    .expect("hashing JIT shapes through fmt cannot fail");
    format!("{:x}", digest.0.finalize())
}

fn jit_preparation_bytes(
    bodies: &[Body],
    enum_shapes: &std::collections::HashMap<u32, u32>,
    struct_shapes: &std::collections::HashMap<Ty, u32>,
) -> usize {
    let body_bytes = bodies.iter().fold(0usize, |total, body| {
        let statements = body
            .blocks
            .iter()
            .map(|block| block.stmts.len())
            .sum::<usize>();
        total
            .saturating_add(std::mem::size_of::<Body>())
            .saturating_add(
                body.locals
                    .len()
                    .saturating_mul(std::mem::size_of::<gossamer_mir::LocalDecl>()),
            )
            .saturating_add(
                body.blocks
                    .len()
                    .saturating_mul(std::mem::size_of::<gossamer_mir::BasicBlock>()),
            )
            .saturating_add(
                statements.saturating_mul(std::mem::size_of::<gossamer_mir::Statement>()),
            )
    });
    body_bytes.saturating_add(
        enum_shapes
            .len()
            .saturating_add(struct_shapes.len())
            .saturating_mul(std::mem::size_of::<(u32, u32)>()),
    )
}

fn jit_mir_fits_pre_admission_budget(bodies: &[Body]) -> bool {
    const DEFAULT_MAX_UNITS: usize = 250_000;
    const DEFAULT_MAX_BODIES: usize = 1_024;
    let max_units = std::env::var("GOS_JIT_MAX_MIR_UNITS")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(DEFAULT_MAX_UNITS);
    let max_bodies = std::env::var("GOS_JIT_MAX_BODIES")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(DEFAULT_MAX_BODIES);
    let units = bodies.iter().fold(0usize, |total, body| {
        total
            .saturating_add(body.locals.len())
            .saturating_add(body.blocks.len())
            .saturating_add(
                body.blocks
                    .iter()
                    .map(|block| block.stmts.len())
                    .sum::<usize>(),
            )
    });
    bodies.len() <= max_bodies && units <= max_units
}

fn jit_rss_sample_and_cap() -> Option<(u64, u64)> {
    let cap_mb = std::env::var("GOS_JIT_MAX_RSS_MB").ok()?;
    let cap_mb = cap_mb.trim().parse::<u64>().ok()?;
    if cap_mb == 0 {
        return None;
    }
    let cap_bytes = cap_mb.saturating_mul(1024 * 1024);
    current_process_rss_bytes().map(|rss| (rss, cap_bytes))
}

fn jit_code_bytes_cap() -> Option<u64> {
    let cap = std::env::var("GOS_JIT_MAX_CODE_BYTES").ok()?;
    let cap = cap.trim().parse::<u64>().ok()?;
    (cap > 0).then_some(cap)
}

fn profile_jit_rss(stage: &str, rss_bytes: u64) {
    if std::env::var_os("GOS_PROFILE_RSS").is_some() {
        eprintln!("rss: stage=jit_{stage} bytes={rss_bytes}");
    }
}

#[cfg(target_os = "linux")]
fn current_process_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        let Some(rest) = line.strip_prefix("VmRSS:") else {
            continue;
        };
        let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
        return Some(kb.saturating_mul(1024));
    }
    None
}

#[cfg(target_os = "macos")]
fn current_process_rss_bytes() -> Option<u64> {
    // macOS reports `ru_maxrss` in bytes (unlike Linux's KiB convention).
    // It is a high-water mark, which is conservative for a JIT admission cap:
    // a process that has already exceeded the cap must not start another
    // native compilation merely because a few pages were later released.
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` points to valid writable storage for the duration of
    // the call, and RUSAGE_SELF requests statistics for this process only.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: a zero return from `getrusage` initializes the complete rusage.
    let rss = unsafe { usage.assume_init() }.ru_maxrss;
    u64::try_from(rss).ok()
}

#[cfg(target_os = "freebsd")]
fn current_process_rss_bytes() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::kinfo_proc>::zeroed();
    let mut len = std::mem::size_of::<libc::kinfo_proc>();
    // SAFETY: `getpid` takes no arguments and cannot fail.
    let pid = unsafe { libc::getpid() };
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    // SAFETY: `mib` names this process's `kinfo_proc`, and `info` / `len`
    // describe writable storage of exactly that record's size.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            info.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null(),
            0,
        )
    };
    if read != 0 || len != std::mem::size_of::<libc::kinfo_proc>() {
        return None;
    }
    // SAFETY: a successful read of the full record initializes it.
    let pages = unsafe { info.assume_init() }.ki_rssize;
    // SAFETY: `sysconf` reads a constant system parameter.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    Some(
        u64::try_from(pages)
            .ok()?
            .saturating_mul(u64::try_from(page).ok()?),
    )
}

#[cfg(windows)]
fn current_process_rss_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>()).ok()?,
        ..Default::default()
    };
    // SAFETY: `counters` is a valid PROCESS_MEMORY_COUNTERS buffer whose
    // `cb` advertises its exact size; GetCurrentProcess returns a valid
    // pseudo-handle for the current process.
    if unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, counters.cb) } == 0 {
        return None;
    }
    u64::try_from(counters.WorkingSetSize).ok()
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    windows
)))]
fn current_process_rss_bytes() -> Option<u64> {
    None
}

/// Builds native shape descriptors for every heap enum whose values
/// can cross the JIT boundary as raw pointers (all variant fields are
/// scalars, strings, or other supported heap enums), registers them in
/// the process-global shape table, and returns `DefId.local -> shape
/// index` for the cranelift eligibility check.
fn build_native_enum_shapes(
    program: &HirProgram,
    tcx: &TyCtxt,
    struct_shapes: &std::collections::HashMap<Ty, u32>,
) -> (
    std::collections::HashMap<u32, u32>,
    Arc<Vec<Arc<crate::value::NativeEnumShape>>>,
) {
    use crate::value::{
        NativeEnumShape, NativeFieldKind, NativeVariantShape, intern_type_name,
        register_native_shapes,
    };
    use gossamer_types::TyKind;
    struct Cand<'a> {
        def_local: u32,
        name: &'a str,
        variants: Vec<(&'a str, Vec<gossamer_types::Ty>, Vec<&'a str>)>,
    }
    let mut cands: Vec<Cand> = Vec::new();
    for item in &program.items {
        let HirItemKind::Adt(adt) = &item.kind else {
            continue;
        };
        let gossamer_hir::HirAdtKind::Enum(variants) = &adt.kind else {
            continue;
        };
        let Some(def) = item.def else { continue };
        let vs: Vec<(&str, Vec<gossamer_types::Ty>, Vec<&str>)> = variants
            .iter()
            .map(|v| {
                (
                    v.name.name.as_str(),
                    v.struct_field_tys.clone().unwrap_or_default(),
                    v.struct_fields
                        .iter()
                        .flatten()
                        .map(|field| field.name.as_str())
                        .collect(),
                )
            })
            .collect();
        cands.push(Cand {
            def_local: def.local,
            name: adt.name.name.as_str(),
            variants: vs,
        });
    }
    let in_set: std::collections::HashSet<u32> = cands.iter().map(|c| c.def_local).collect();
    // A struct of scalars one word wide sits in its variant's slot as that
    // word on every tier, so it crosses as its struct shape.
    let inline_struct = |t: gossamer_types::Ty| -> Option<u32> {
        let index = *struct_shapes.get(&t)?;
        let shape = crate::value::native_struct_shape(index)?;
        let scalar = shape.fields.iter().all(|(_, kind)| {
            matches!(
                kind,
                NativeFieldKind::I64
                    | NativeFieldKind::F64
                    | NativeFieldKind::Bool
                    | NativeFieldKind::Char
            )
        });
        (scalar && shape.words == 1 && tcx.slot_bytes(t) <= 8 && !tcx.is_boxed_enum_payload(t))
            .then_some(index)
    };
    // A struct of scalars of any width, which a variant and a `Vec` hold
    // inline.
    let scalar_struct = |t: gossamer_types::Ty| -> Option<u32> {
        let index = *struct_shapes.get(&t)?;
        let shape = crate::value::native_struct_shape(index)?;
        shape
            .fields
            .iter()
            .all(|(_, kind)| {
                matches!(
                    kind,
                    NativeFieldKind::I64
                        | NativeFieldKind::F64
                        | NativeFieldKind::Bool
                        | NativeFieldKind::Char
                )
            })
            .then_some(index)
    };
    // A variant field is JIT-marshallable when it is a scalar / string, a
    // supported heap enum, a `Vec<Enum>` of a supported enum, or a
    // `Vec<(String, Enum)>` of a supported enum (the recursive `Arr` / `Obj`
    // shapes). The inner-enum support is consulted through the running
    // fixpoint set so a Vec of a still-supported enum keeps the parent alive.
    // An `Option` / `Result` variant field sits in its node as two words; its
    // arms may each hold a scalar, a string, or a supported enum (a nested
    // carrier would need a box of its own).
    let carrier_payloads = |t: gossamer_types::Ty| -> Option<Vec<gossamer_types::Ty>> {
        let TyKind::Adt { def, substs } = tcx.kind_of(t) else {
            return None;
        };
        let arms = substs.types();
        match def.local {
            local if local == u32::MAX - 1 => Some(vec![*arms.first()?]),
            u32::MAX => Some(vec![*arms.first()?, *arms.get(1)?]),
            _ => None,
        }
    };
    let carrier_arm_supported =
        |t: gossamer_types::Ty, supported: &std::collections::HashSet<u32>| match tcx.kind_of(t) {
            TyKind::Unit
            | TyKind::Int(_)
            | TyKind::Float(gossamer_types::FloatTy::F64)
            | TyKind::Bool
            | TyKind::Char
            | TyKind::String => true,
            // Every user enum is a heap node on the JIT, which this shape
            // table describes.
            TyKind::Adt { def, .. } => supported.contains(&def.local),
            _ => false,
        };
    let field_supported = |t: gossamer_types::Ty,
                           supported: &std::collections::HashSet<u32>|
     -> bool {
        if let Some(arms) = carrier_payloads(t) {
            return arms
                .iter()
                .all(|arm| carrier_arm_supported(*arm, supported));
        }
        match tcx.kind_of(t) {
            TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::String => {
                true
            }
            TyKind::Adt { def, .. } => supported.contains(&def.local) || scalar_struct(t).is_some(),
            TyKind::Vec(inner) | TyKind::Slice(inner) => match tcx.kind_of(*inner) {
                TyKind::String => true,
                TyKind::Adt { def, .. } => {
                    supported.contains(&def.local) || scalar_struct(*inner).is_some()
                }
                TyKind::Tuple(elems) if elems.len() == 2 => {
                    matches!(tcx.kind_of(elems[0]), TyKind::String)
                        && matches!(
                            tcx.kind_of(elems[1]),
                            TyKind::Adt { def, .. } if supported.contains(&def.local)
                        )
                }
                _ => false,
            },
            _ => false,
        }
    };
    // Fixpoint: drop enums with unsupported fields (or fields of
    // dropped enums) until stable.
    let mut supported: std::collections::HashSet<u32> = in_set.clone();
    loop {
        let mut changed = false;
        for c in &cands {
            if !supported.contains(&c.def_local) {
                continue;
            }
            let blocking = c.variants.iter().find_map(|(variant, tys, _)| {
                tys.iter()
                    .find(|t| !field_supported(**t, &supported))
                    .map(|t| (variant, *t))
            });
            if let Some((variant, ty)) = blocking {
                if jit_call::jit_trace() {
                    eprintln!(
                        "jit: enum-shape-reject {} (variant {variant} field {:?})",
                        c.name,
                        tcx.kind_of(ty)
                    );
                }
                supported.remove(&c.def_local);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let kept: Vec<&Cand> = cands
        .iter()
        .filter(|c| supported.contains(&c.def_local))
        .collect();
    if kept.is_empty() {
        return (std::collections::HashMap::new(), Arc::new(Vec::new()));
    }
    // Two-phase index assignment so recursive/mutual references
    // resolve: indices are decided up front, shapes built after. The
    // base read and the registration run under one lock inside
    // `register_native_shapes`, so two concurrent loads can't assign
    // overlapping indices.
    register_native_shapes(|base| {
        let idx_of: std::collections::HashMap<u32, u32> = kept
            .iter()
            .enumerate()
            .map(|(i, c)| (c.def_local, base + u32::try_from(i).unwrap_or(0)))
            .collect();
        let shapes: Vec<std::sync::Arc<NativeEnumShape>> = kept
            .iter()
            .map(|c| {
                let tagged = !c.variants.is_empty() && c.variants.len() <= 4;
                let variants: Vec<NativeVariantShape> = c
                    .variants
                    .iter()
                    .map(|(vname, tys, names)| NativeVariantShape {
                        name: intern_type_name(vname),
                        field_names: names.iter().map(|n| intern_type_name(n)).collect(),
                        tag: std::sync::OnceLock::new(),
                        fields: tys
                            .iter()
                            .map(|t| match tcx.kind_of(*t) {
                                _ if carrier_payloads(*t).is_some() => {
                                    NativeFieldKind::Carrier(native_carrier_shape(tcx, *t, &idx_of))
                                }
                                TyKind::Int(_) => NativeFieldKind::I64,
                                TyKind::Float(_) => NativeFieldKind::F64,
                                TyKind::Bool => NativeFieldKind::Bool,
                                TyKind::Char => NativeFieldKind::Char,
                                TyKind::String => NativeFieldKind::Str,
                                TyKind::Adt { def, .. } => match idx_of.get(&def.local) {
                                    Some(index) => NativeFieldKind::Enum(*index),
                                    None => match inline_struct(*t) {
                                        Some(index) => NativeFieldKind::Struct(index),
                                        None => {
                                            let shape = scalar_struct(*t)
                                                .expect("filtered by the supported fixpoint");
                                            NativeFieldKind::InlineStruct {
                                                shape,
                                                words: crate::value::native_struct_shape(shape)
                                                    .map_or(1, |s| s.words as u32),
                                            }
                                        }
                                    },
                                },
                                TyKind::Vec(inner) | TyKind::Slice(inner) => {
                                    match tcx.kind_of(*inner) {
                                        TyKind::String => NativeFieldKind::VecStr,
                                        TyKind::Adt { def, .. } => match idx_of.get(&def.local) {
                                            Some(index) => NativeFieldKind::VecEnum(*index),
                                            None => NativeFieldKind::VecStruct(
                                                scalar_struct(*inner)
                                                    .expect("filtered by the supported fixpoint"),
                                            ),
                                        },
                                        TyKind::Tuple(elems) if elems.len() == 2 => {
                                            let TyKind::Adt { def, .. } = tcx.kind_of(elems[1])
                                            else {
                                                unreachable!("filtered by the supported fixpoint")
                                            };
                                            NativeFieldKind::VecStrEnumTuple(idx_of[&def.local])
                                        }
                                        _ => unreachable!("filtered by the supported fixpoint"),
                                    }
                                }
                                _ => unreachable!("filtered by the supported fixpoint"),
                            })
                            .collect(),
                    })
                    .collect();
                std::sync::Arc::new(NativeEnumShape {
                    enum_name: intern_type_name(c.name),
                    index: idx_of[&c.def_local],
                    tagged,
                    // Compiled code holds an enum no variant of which carries
                    // a field as its variant index.
                    by_index: variants.iter().all(|v| v.fields.is_empty()),
                    variants,
                    rc_meta: std::sync::OnceLock::new(),
                })
            })
            .collect();
        let handles = Arc::new(shapes.clone());
        (shapes, (idx_of, handles))
    })
}

/// The carrier shape of an `Option` / `Result` variant field whose arms the
/// enum shape builder accepted: scalars, strings, and enums of `idx_of`.
fn native_carrier_shape(
    tcx: &TyCtxt,
    ty: gossamer_types::Ty,
    idx_of: &std::collections::HashMap<u32, u32>,
) -> gossamer_abi::jit_carrier::CarrierShape {
    use gossamer_abi::jit_carrier::{CarrierNode, CarrierShape};
    use gossamer_types::TyKind;
    let TyKind::Adt { def, substs } = tcx.kind_of(ty) else {
        unreachable!("filtered by the supported fixpoint")
    };
    let mut nodes = vec![if def.local == u32::MAX {
        CarrierNode::Result
    } else {
        CarrierNode::Option
    }];
    let mut enum_shape = None;
    for arm in substs.types() {
        nodes.push(match tcx.kind_of(arm) {
            TyKind::Unit => CarrierNode::Unit,
            TyKind::Int(_) => CarrierNode::I64,
            TyKind::Float(_) => CarrierNode::F64,
            TyKind::Bool => CarrierNode::Bool,
            TyKind::Char => CarrierNode::Char,
            TyKind::String => CarrierNode::Str,
            TyKind::Adt { def, .. } => {
                enum_shape = idx_of.get(&def.local).copied();
                CarrierNode::Enum
            }
            _ => unreachable!("filtered by the supported fixpoint"),
        });
    }
    // The supported fixpoint admits only well-formed one-level trees.
    let shape = CarrierShape::from_nodes(&nodes).unwrap();
    match enum_shape {
        Some(index) => shape.with_enum_shape(index),
        None => shape,
    }
}

/// Builds native shape descriptors for every user struct whose fields are
/// scalars or `String`, registers them in the process-global struct-shape
/// table, and returns `struct type -> shape index` for the Cranelift
/// eligibility check. A registered struct is a flat field-slot block at the
/// JIT boundary - one 8-byte slot per field. String slots own temporary
/// native strings that the trampoline copies out and frees after the call.
/// The shapes a second struct-shape pass reads: the enum shapes by
/// definition, and the struct shapes the first pass built.
type PriorShapes<'a> = (
    &'a std::collections::HashMap<u32, u32>,
    &'a std::collections::HashMap<Ty, u32>,
);

/// With `prior`, the pass admits only structs a field of which is a
/// fieldless enum, each such field crossing as its variant index.
fn build_native_struct_shapes(
    program: &HirProgram,
    tcx: &TyCtxt,
    prior: Option<PriorShapes<'_>>,
) -> (
    std::collections::HashMap<Ty, u32>,
    Arc<Vec<Arc<crate::value::NativeStructShape>>>,
) {
    use crate::value::{
        NativeFieldKind, NativeFieldPlacement, NativeStructShape, intern_type_name,
        register_native_struct_shapes,
    };
    use gossamer_types::{IntTy, TyKind};
    /// A field's kind, with a nested struct named by its definition until the
    /// shape table assigns indices.
    #[derive(Clone, Copy)]
    enum Field {
        Kind(NativeFieldKind),
        Nested(u32),
    }
    struct Cand<'a> {
        def: gossamer_resolve::DefId,
        def_local: u32,
        name: &'a str,
        fields: Vec<(&'a str, Field)>,
        placements: Vec<NativeFieldPlacement>,
        words: usize,
    }
    let scalar_kind = |t: gossamer_types::Ty| match tcx.kind_of(t) {
        TyKind::Int(_) => Some(NativeFieldKind::I64),
        TyKind::Float(_) => Some(NativeFieldKind::F64),
        TyKind::Bool => Some(NativeFieldKind::Bool),
        TyKind::Char => Some(NativeFieldKind::Char),
        _ => None,
    };
    let structs: Vec<(&HirItem, u32, &Vec<gossamer_ast::Ident>)> = program
        .items
        .iter()
        .filter_map(|item| {
            let HirItemKind::Adt(adt) = &item.kind else {
                return None;
            };
            let gossamer_hir::HirAdtKind::Struct(names) = &adt.kind else {
                return None;
            };
            Some((item, item.def?.local, names))
        })
        .collect();
    // Structs whose fields are all scalars: those nest inline in another shape.
    let nested: std::collections::HashSet<u32> = structs
        .iter()
        .filter(|(item, _, names)| {
            !names.is_empty()
                && item
                    .def
                    .and_then(|def| tcx.struct_field_tys(def))
                    .is_some_and(|tys| {
                        tys.len() == names.len() && tys.iter().all(|t| scalar_kind(*t).is_some())
                    })
        })
        .map(|(_, local, _)| *local)
        .collect();
    // A nested scalar struct a second pass names took its index in the first.
    let prior_struct_index = |local: u32| {
        let (_, structs) = prior?;
        let ty = tcx.interned(&TyKind::Adt {
            def: gossamer_resolve::DefId::local(local),
            substs: gossamer_types::Substs::new(),
        })?;
        structs.get(&ty).copied()
    };
    let mut cands: Vec<Cand> = Vec::new();
    for (item, def_local, field_names) in &structs {
        let HirItemKind::Adt(adt) = &item.kind else {
            continue;
        };
        let Some(def) = item.def else { continue };
        if field_names.is_empty() {
            continue;
        }
        let Some(field_tys) = tcx.struct_field_tys(def) else {
            continue;
        };
        if field_tys.len() != field_names.len() {
            continue;
        }
        let mut fields = Vec::with_capacity(field_names.len());
        let mut supported = true;
        for (n, t) in field_names.iter().zip(field_tys.iter()) {
            let kind = match tcx.kind_of(*t) {
                TyKind::String => Field::Kind(NativeFieldKind::Str),
                TyKind::Vec(elem) if matches!(tcx.kind_of(*elem), TyKind::Int(IntTy::I64)) => {
                    Field::Kind(NativeFieldKind::VecI64)
                }
                TyKind::Vec(elem)
                    if matches!(
                        tcx.kind_of(*elem),
                        TyKind::Float(gossamer_types::FloatTy::F64)
                    ) =>
                {
                    Field::Kind(NativeFieldKind::VecF64)
                }
                TyKind::Vec(elem) if matches!(tcx.kind_of(*elem), TyKind::Int(IntTy::U8)) => {
                    Field::Kind(NativeFieldKind::VecU8)
                }
                // A `sync` atomic or `Mutex`: the runtime object both tiers
                // share.
                TyKind::Adt { def: inner, .. } if crate::value::is_sync_handle_def(inner.local) => {
                    Field::Kind(NativeFieldKind::SyncHandle(u32::MAX - inner.local))
                }
                TyKind::Adt { def: inner, .. }
                    if inner.local != *def_local && nested.contains(&inner.local) =>
                {
                    if prior.is_none() {
                        Field::Nested(inner.local)
                    } else if let Some(index) = prior_struct_index(inner.local) {
                        Field::Kind(NativeFieldKind::Struct(index))
                    } else {
                        supported = false;
                        break;
                    }
                }
                TyKind::Adt { def: inner, .. }
                    if let Some((enums, _)) = prior
                        && let Some(index) = enums.get(&inner.local)
                        && tcx
                            .enum_variant_tys(*inner)
                            .is_some_and(|variants| variants.iter().all(Vec::is_empty)) =>
                {
                    Field::Kind(NativeFieldKind::Enum(*index))
                }
                _ => match scalar_kind(*t) {
                    Some(k) => Field::Kind(k),
                    None => {
                        supported = false;
                        break;
                    }
                },
            };
            fields.push((n.name.as_str(), kind));
        }
        if !supported {
            continue;
        }
        let holds_enum = fields
            .iter()
            .any(|(_, field)| matches!(field, Field::Kind(NativeFieldKind::Enum(_))));
        if prior.is_some() && !holds_enum {
            continue;
        }
        let (placements, words) = match tcx.packed_struct_layout(def) {
            Some(layout) => {
                let placements = field_tys
                    .iter()
                    .zip(layout.field_offsets.iter().zip(&layout.field_bytes))
                    .map(|(ty, (offset, bytes))| NativeFieldPlacement {
                        offset: *offset,
                        bytes: u8::try_from(*bytes).unwrap_or(8),
                        signed: matches!(
                            tcx.kind_of(*ty),
                            TyKind::Int(IntTy::I8 | IntTy::I16 | IntTy::I32)
                        ),
                    })
                    .collect();
                (placements, (layout.size as usize).div_ceil(8))
            }
            None => {
                // Word-per-leaf layout. A nested struct spans the words the
                // compiled tier gives it: its packed size when it packs, else
                // a word per (scalar) field.
                let mut at = 0u32;
                let mut placements = Vec::with_capacity(fields.len());
                for (_, field) in &fields {
                    let width = match field {
                        Field::Nested(inner) => structs
                            .iter()
                            .find(|(_, local, _)| local == inner)
                            .map_or(1, |(item, _, names)| {
                                item.def
                                    .and_then(|d| tcx.packed_struct_layout(d))
                                    .map_or(names.len() as u32, |layout| layout.size / 8)
                            }),
                        // A nested struct a second pass resolved spans the
                        // words its registered shape does.
                        Field::Kind(NativeFieldKind::Struct(index)) => {
                            crate::value::native_struct_shape(*index)
                                .map_or(1, |shape| u32::try_from(shape.words).unwrap_or(1))
                        }
                        Field::Kind(_) => 1,
                    };
                    placements.push(NativeFieldPlacement {
                        offset: at * 8,
                        bytes: if width == 1 {
                            8
                        } else {
                            u8::try_from(width * 8).unwrap_or(u8::MAX)
                        },
                        signed: true,
                    });
                    at += width;
                }
                (placements, at as usize)
            }
        };
        cands.push(Cand {
            def,
            def_local: *def_local,
            name: adt.name.name.as_str(),
            fields,
            placements,
            words,
        });
    }
    if cands.is_empty() {
        return (std::collections::HashMap::new(), Arc::new(Vec::new()));
    }
    register_native_struct_shapes(|base| {
        let idx_of: std::collections::HashMap<u32, u32> = cands
            .iter()
            .enumerate()
            .map(|(i, c)| (c.def_local, base + u32::try_from(i).unwrap_or(0)))
            .collect();
        let shapes: Vec<std::sync::Arc<NativeStructShape>> = cands
            .iter()
            .map(|c| {
                let fields = c
                    .fields
                    .iter()
                    .map(|(n, f)| {
                        let kind = match f {
                            Field::Kind(k) => *k,
                            Field::Nested(local) => NativeFieldKind::Struct(idx_of[local]),
                        };
                        (intern_type_name(n), kind)
                    })
                    .collect();
                std::sync::Arc::new(NativeStructShape {
                    struct_name: intern_type_name(c.name),
                    index: idx_of[&c.def_local],
                    fields,
                    placements: c.placements.clone(),
                    words: c.words,
                })
            })
            .collect();
        let handles = Arc::new(shapes.clone());
        let parameters = cands
            .iter()
            .filter_map(|c| {
                let ty = tcx.interned(&TyKind::Adt {
                    def: c.def,
                    substs: gossamer_types::Substs::new(),
                })?;
                Some((ty, idx_of[&c.def_local]))
            })
            .collect();
        (shapes, (parameters, handles))
    })
}

/// The shapes of the records boxed by the `Frozen` and drop-type parameters
/// of `bodies`, keyed by the box's type. A record is the boxed struct or
/// tuple itself, or a one-element tuple of any other value, and takes a shape
/// when every field is a scalar, a `String`, a `Vec` of `i64`, `f64`, `u8`,
/// or `String`, or a struct of scalars already shaped.
fn build_box_record_shapes(
    bodies: &[gossamer_mir::Body],
    tcx: &TyCtxt,
    struct_shapes: &std::collections::HashMap<Ty, u32>,
) -> (
    std::collections::HashMap<Ty, u32>,
    Arc<Vec<Arc<crate::value::NativeStructShape>>>,
) {
    use crate::value::{
        NativeFieldKind, NativeFieldPlacement, NativeStructShape, intern_type_name,
        register_native_struct_shapes,
    };
    use gossamer_types::{FloatTy, IntTy, TyKind};
    const FROZEN_DEF_LOCAL: u32 = u32::MAX - 60;
    let is_box = |ty: Ty| matches!(tcx.kind_of(ty), TyKind::Adt { def, .. } if def.local == FROZEN_DEF_LOCAL);
    let mut boxes: Vec<Ty> = Vec::new();
    for body in bodies {
        for param in 1..=body.arity {
            let mut ty = body.local_ty(gossamer_mir::Local(param));
            while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
                ty = *inner;
            }
            let box_ty = match tcx.kind_of(ty) {
                _ if is_box(ty) => Some(ty),
                TyKind::Adt { def, substs } if tcx.is_drop_type(*def) => tcx
                    .adt_field_tys(*def, substs)
                    .and_then(|fields| fields.first().copied())
                    .filter(|field| is_box(*field)),
                _ => None,
            };
            if let Some(box_ty) = box_ty
                && !boxes.contains(&box_ty)
            {
                boxes.push(box_ty);
            }
        }
    }
    let field_kind = |t: Ty| -> Option<(NativeFieldKind, u32)> {
        match tcx.kind_of(t) {
            TyKind::Int(int) if !int.is_wide() => Some((NativeFieldKind::I64, 1)),
            TyKind::Float(_) => Some((NativeFieldKind::F64, 1)),
            TyKind::Bool => Some((NativeFieldKind::Bool, 1)),
            TyKind::Char => Some((NativeFieldKind::Char, 1)),
            TyKind::String => Some((NativeFieldKind::Str, 1)),
            TyKind::Vec(elem) => match tcx.kind_of(*elem) {
                TyKind::Int(IntTy::I64) => Some((NativeFieldKind::VecI64, 1)),
                TyKind::Float(FloatTy::F64) => Some((NativeFieldKind::VecF64, 1)),
                TyKind::Int(IntTy::U8) => Some((NativeFieldKind::VecU8, 1)),
                TyKind::String => Some((NativeFieldKind::VecStr, 1)),
                _ => None,
            },
            TyKind::Adt { .. } => struct_shapes
                .get(&t)
                .and_then(|index| crate::value::native_struct_shape(*index))
                .filter(|shape| {
                    shape.fields.iter().all(|(_, kind)| {
                        matches!(
                            kind,
                            NativeFieldKind::I64
                                | NativeFieldKind::F64
                                | NativeFieldKind::Bool
                                | NativeFieldKind::Char
                        )
                    })
                })
                .map(|shape| {
                    (
                        NativeFieldKind::Struct(shape.index),
                        u32::try_from(shape.words).unwrap_or(u32::MAX),
                    )
                }),
            _ => None,
        }
    };
    struct Cand {
        box_ty: Ty,
        fields: Vec<NativeFieldKind>,
        placements: Vec<NativeFieldPlacement>,
        words: usize,
    }
    let mut cands: Vec<Cand> = Vec::new();
    for box_ty in boxes {
        let TyKind::Adt { substs, .. } = tcx.kind_of(box_ty) else {
            continue;
        };
        let Some(payload) = substs.types().first().copied() else {
            continue;
        };
        let (record, field_tys) = match tcx.kind_of(payload) {
            TyKind::Tuple(elems) => (payload, elems.clone()),
            TyKind::Adt { def, substs } if tcx.struct_field_tys(*def).is_some() => {
                let Some(fields) = tcx.adt_field_tys(*def, substs) else {
                    continue;
                };
                (payload, fields.to_vec())
            }
            _ => match tcx.interned(&TyKind::Tuple(vec![payload])) {
                Some(record) => (record, vec![payload]),
                None => continue,
            },
        };
        let Some(kinds) = field_tys
            .iter()
            .map(|t| field_kind(*t))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let (placements, words) = match tcx.packed_layout(record) {
            Some(layout) => (
                field_tys
                    .iter()
                    .zip(layout.field_offsets.iter().zip(&layout.field_bytes))
                    .map(|(ty, (offset, bytes))| NativeFieldPlacement {
                        offset: *offset,
                        bytes: u8::try_from(*bytes).unwrap_or(8),
                        signed: matches!(
                            tcx.kind_of(*ty),
                            TyKind::Int(IntTy::I8 | IntTy::I16 | IntTy::I32)
                        ),
                    })
                    .collect(),
                (layout.size as usize).div_ceil(8),
            ),
            None => {
                let mut at = 0u32;
                let placements = kinds
                    .iter()
                    .map(|(_, width)| {
                        let place = NativeFieldPlacement {
                            offset: at * 8,
                            bytes: u8::try_from(width * 8).unwrap_or(u8::MAX),
                            signed: true,
                        };
                        at += width;
                        place
                    })
                    .collect();
                (placements, at as usize)
            }
        };
        cands.push(Cand {
            box_ty,
            fields: kinds.into_iter().map(|(kind, _)| kind).collect(),
            placements,
            words,
        });
    }
    if cands.is_empty() {
        return (std::collections::HashMap::new(), Arc::new(Vec::new()));
    }
    register_native_struct_shapes(|base| {
        let shapes: Vec<Arc<NativeStructShape>> = cands
            .iter()
            .enumerate()
            .map(|(i, c)| {
                Arc::new(NativeStructShape {
                    struct_name: intern_type_name("record"),
                    index: base + u32::try_from(i).unwrap_or(0),
                    fields: c
                        .fields
                        .iter()
                        .enumerate()
                        .map(|(at, kind)| (intern_type_name(&at.to_string()), *kind))
                        .collect(),
                    placements: c.placements.clone(),
                    words: c.words,
                })
            })
            .collect();
        let parameters = cands
            .iter()
            .enumerate()
            .map(|(i, c)| (c.box_ty, base + u32::try_from(i).unwrap_or(0)))
            .collect();
        let handles = Arc::new(shapes.clone());
        (shapes, (parameters, handles))
    })
}

/// The shapes of the instantiations of generic structs whose fields, with
/// the instantiation's arguments applied, are all ones a shape carries:
/// scalars, strings, atomics, or a struct of scalars already shaped. A
/// generic struct keeps one word per field (see `TyCtxt::packed_layout`).
fn build_generic_struct_shapes(
    program: &HirProgram,
    tcx: &TyCtxt,
    struct_shapes: &std::collections::HashMap<Ty, u32>,
) -> (
    std::collections::HashMap<Ty, u32>,
    Arc<Vec<Arc<crate::value::NativeStructShape>>>,
) {
    use crate::value::{
        NativeFieldKind, NativeFieldPlacement, NativeStructShape, intern_type_name,
        register_native_struct_shapes,
    };
    use gossamer_types::TyKind;
    struct Cand<'a> {
        ty: Ty,
        name: &'a str,
        fields: Vec<(&'a str, NativeFieldKind)>,
        placements: Vec<NativeFieldPlacement>,
        words: usize,
    }
    let mut cands: Vec<Cand> = Vec::new();
    for item in &program.items {
        let HirItemKind::Adt(adt) = &item.kind else {
            continue;
        };
        let gossamer_hir::HirAdtKind::Struct(names) = &adt.kind else {
            continue;
        };
        let Some(def) = item.def else { continue };
        if names.is_empty() {
            continue;
        }
        for (ty, field_tys) in tcx.struct_instantiations(def) {
            if field_tys.len() != names.len() {
                continue;
            }
            let mut fields = Vec::with_capacity(names.len());
            let mut placements = Vec::with_capacity(names.len());
            let mut at = 0u32;
            let mut supported = true;
            for (n, t) in names.iter().zip(field_tys.iter()) {
                let (kind, width) = match tcx.kind_of(*t) {
                    TyKind::Int(_) => (NativeFieldKind::I64, 1),
                    TyKind::Float(_) => (NativeFieldKind::F64, 1),
                    TyKind::Bool => (NativeFieldKind::Bool, 1),
                    TyKind::Char => (NativeFieldKind::Char, 1),
                    TyKind::String => (NativeFieldKind::Str, 1),
                    TyKind::Adt { def: inner, .. }
                        if crate::value::is_sync_handle_def(inner.local) =>
                    {
                        (NativeFieldKind::SyncHandle(u32::MAX - inner.local), 1)
                    }
                    TyKind::Adt { .. } => {
                        let nested = struct_shapes
                            .get(t)
                            .and_then(|index| crate::value::native_struct_shape(*index))
                            .filter(|shape| {
                                shape.fields.iter().all(|(_, kind)| {
                                    matches!(
                                        kind,
                                        NativeFieldKind::I64
                                            | NativeFieldKind::F64
                                            | NativeFieldKind::Bool
                                            | NativeFieldKind::Char
                                    )
                                })
                            });
                        match nested {
                            Some(shape) => (
                                NativeFieldKind::Struct(shape.index),
                                u32::try_from(shape.words).unwrap_or(u32::MAX),
                            ),
                            None => {
                                supported = false;
                                break;
                            }
                        }
                    }
                    _ => {
                        supported = false;
                        break;
                    }
                };
                placements.push(NativeFieldPlacement {
                    offset: at * 8,
                    bytes: u8::try_from(width * 8).unwrap_or(u8::MAX),
                    signed: true,
                });
                at += width;
                fields.push((n.name.as_str(), kind));
            }
            if supported {
                cands.push(Cand {
                    ty,
                    name: adt.name.name.as_str(),
                    fields,
                    placements,
                    words: at as usize,
                });
            }
        }
    }
    if cands.is_empty() {
        return (std::collections::HashMap::new(), Arc::new(Vec::new()));
    }
    register_native_struct_shapes(|base| {
        let shapes: Vec<Arc<NativeStructShape>> = cands
            .iter()
            .enumerate()
            .map(|(i, c)| {
                Arc::new(NativeStructShape {
                    struct_name: intern_type_name(c.name),
                    index: base + u32::try_from(i).unwrap_or(0),
                    fields: c
                        .fields
                        .iter()
                        .map(|(n, kind)| (intern_type_name(n), *kind))
                        .collect(),
                    placements: c.placements.clone(),
                    words: c.words,
                })
            })
            .collect();
        let parameters = cands
            .iter()
            .enumerate()
            .map(|(i, c)| (c.ty, base + u32::try_from(i).unwrap_or(0)))
            .collect();
        let handles = Arc::new(shapes.clone());
        (shapes, (parameters, handles))
    })
}

/// Every `const` item declared inside a function body, at any depth.
fn nested_const_items(program: &gossamer_hir::HirProgram) -> Vec<&HirItem> {
    fn in_block<'p>(block: &'p gossamer_hir::HirBlock, out: &mut Vec<&'p HirItem>) {
        for stmt in &block.stmts {
            match &stmt.kind {
                gossamer_hir::HirStmtKind::Item(item) => in_item(item, out, true),
                gossamer_hir::HirStmtKind::Let { init: Some(e), .. }
                | gossamer_hir::HirStmtKind::Expr { expr: e, .. }
                | gossamer_hir::HirStmtKind::Defer(e) => in_expr(e, out),
                gossamer_hir::HirStmtKind::Let { init: None, .. } => {}
            }
        }
        if let Some(tail) = &block.tail {
            in_expr(tail, out);
        }
    }
    fn in_expr<'p>(expr: &'p gossamer_hir::HirExpr, out: &mut Vec<&'p HirItem>) {
        if let gossamer_hir::HirExprKind::Block(block) = &expr.kind {
            in_block(block, out);
            return;
        }
        gossamer_hir::for_each_child_expr(expr, &mut |child| in_expr(child, out));
    }
    fn in_item<'p>(item: &'p HirItem, out: &mut Vec<&'p HirItem>, nested: bool) {
        let bodies: Vec<&gossamer_hir::HirBlock> = match &item.kind {
            HirItemKind::Const(_) => {
                if nested {
                    out.push(item);
                }
                Vec::new()
            }
            HirItemKind::Fn(decl) => decl.body.iter().map(|body| &body.block).collect(),
            HirItemKind::Impl(decl) => decl
                .methods
                .iter()
                .filter_map(|m| m.body.as_ref().map(|body| &body.block))
                .collect(),
            HirItemKind::Trait(decl) => decl
                .methods
                .iter()
                .filter_map(|m| m.body.as_ref().map(|body| &body.block))
                .collect(),
            HirItemKind::Static(_) | HirItemKind::Adt(_) => Vec::new(),
        };
        for block in bodies {
            in_block(block, out);
        }
    }
    let mut out = Vec::new();
    for item in &program.items {
        in_item(item, &mut out, false);
    }
    out
}

/// The name a struct declared in `module_path` builds its values under.
fn struct_identity(module_path: &[String], name: &str) -> String {
    if module_path.is_empty() {
        return name.to_string();
    }
    format!("{}::{name}", module_path.join("::"))
}
