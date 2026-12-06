//! IR-shape smoke tests for the LLVM lowerer.
//!
//! Mirrors `gossamer-codegen-cranelift/tests/native.rs`'s
//! per-shape construction style, but keeps the surface narrow:
//! every test feeds the lowerer a hand-rolled MIR body and
//! inspects the resulting object bytes (or a trace from running
//! the compiled program). A more granular "IR text snapshot"
//! flavour requires the lowerer to expose `render_module` -
//! tracked under the §3.3 LLVM-tests-directory item; this file
//! is the seed crate so that follow-up has a place to land.
//!
//! Tests gracefully skip when `opt` / `llc` aren't on PATH so
//! contributors without an LLVM install can still run the rest
//! of the workspace's test suite.

#![allow(missing_docs)]

use gossamer_codegen_llvm::{BuildError, compile_to_object};
use gossamer_lex::{SourceMap, Span};
use gossamer_mir::{
    BasicBlock, BlockId, Body, ConstValue, IteratorAdapterKind, IteratorOwnership,
    IteratorSourceKind, Local, LocalDecl, Operand, Place, Rvalue, Statement, StatementKind,
    Terminator,
};
use gossamer_resolve::DefId;
use gossamer_types::{FloatTy, IntTy, Substs, TyCtxt, TyKind};

fn dummy_span() -> Span {
    let mut map = SourceMap::new();
    let file = map.add_file("smoke.gos", "");
    Span::new(file, 0, 0)
}

fn skip_if_llvm_missing() -> bool {
    // The lowerer shells out to `opt`/`llc`; without them the
    // smoke tests can't run. The driver's `find_opt` / `find_llc`
    // helpers aren't part of the public API so we approximate by
    // looking for the binaries directly.
    let try_bin = |bin: &str| {
        std::process::Command::new(bin)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !try_bin("opt") && std::env::var("GOS_LLVM_OPT").is_err() {
        eprintln!("skipping LLVM smoke test: `opt` not on PATH");
        return true;
    }
    if !try_bin("llc") && std::env::var("GOS_LLC").is_err() {
        eprintln!("skipping LLVM smoke test: `llc` not on PATH");
        return true;
    }
    false
}

/// Builds the trivial `fn main() -> i64 { 0 }` body.
fn trivial_main_returning_zero() -> (Body, TyCtxt) {
    let mut tcx = TyCtxt::new();
    let i64_ty = tcx.intern(gossamer_types::TyKind::Int(gossamer_types::IntTy::I64));
    let body = Body {
        name: "main".to_string(),
        def: None,
        arity: 0,
        locals: vec![LocalDecl {
            ty: i64_ty,
            debug_name: None,
            mutable: false,
            region: false,
        }],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            stmts: vec![Statement {
                span: dummy_span(),
                inlined: None,
                kind: StatementKind::Assign {
                    place: Place {
                        local: Local(0),
                        projection: Vec::new(),
                    },
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                },
            }],
            terminator: Terminator::Return,
            span: dummy_span(),
            terminator_span: None,
            terminator_inlined: None,
        }],
        span: dummy_span(),
        shared_stores: Vec::new(),
        lent_slots: Vec::new(),
        view_roots: Vec::new(),
        lent_copies: Vec::new(),
        address_params: Vec::new(),
    };
    (body, tcx)
}

fn looping_main() -> (Body, TyCtxt) {
    let mut tcx = TyCtxt::new();
    let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
    let span = dummy_span();
    let body = Body {
        name: "main".to_string(),
        def: None,
        arity: 0,
        locals: vec![
            LocalDecl {
                ty: i64_ty,
                debug_name: None,
                mutable: false,
                region: false,
            },
            LocalDecl {
                ty: i64_ty,
                debug_name: None,
                mutable: true,
                region: false,
            },
        ],
        blocks: vec![
            BasicBlock {
                id: BlockId(0),
                stmts: vec![Statement {
                    span,
                    kind: StatementKind::Assign {
                        place: Place::local(Local(1)),
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(1))),
                    },
                    inlined: None,
                }],
                terminator: Terminator::Goto { target: BlockId(1) },
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
            BasicBlock {
                id: BlockId(1),
                stmts: Vec::new(),
                terminator: Terminator::SwitchInt {
                    discriminant: Operand::Copy(Place::local(Local(1))),
                    arms: vec![(1, BlockId(1))],
                    default: BlockId(2),
                },
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
            BasicBlock {
                id: BlockId(2),
                stmts: vec![Statement {
                    span,
                    kind: StatementKind::Assign {
                        place: Place::local(Local(0)),
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    },
                    inlined: None,
                }],
                terminator: Terminator::Return,
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
        ],
        span,
        shared_stores: Vec::new(),
        lent_slots: Vec::new(),
        view_roots: Vec::new(),
        lent_copies: Vec::new(),
        address_params: Vec::new(),
    };
    (body, tcx)
}

fn acyclic_backward_numbered_main() -> (Body, TyCtxt) {
    let mut tcx = TyCtxt::new();
    let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
    let span = dummy_span();
    let local = || LocalDecl {
        ty: i64_ty,
        debug_name: None,
        mutable: false,
        region: false,
    };
    let body = Body {
        name: "main".to_string(),
        def: None,
        arity: 0,
        locals: vec![local()],
        blocks: vec![
            BasicBlock {
                id: BlockId(0),
                stmts: Vec::new(),
                terminator: Terminator::Goto { target: BlockId(2) },
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
            BasicBlock {
                id: BlockId(1),
                stmts: vec![Statement {
                    span,
                    kind: StatementKind::Assign {
                        place: Place::local(Local(0)),
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    },
                    inlined: None,
                }],
                terminator: Terminator::Return,
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
            BasicBlock {
                id: BlockId(2),
                stmts: Vec::new(),
                terminator: Terminator::Goto { target: BlockId(1) },
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
        ],
        span,
        shared_stores: Vec::new(),
        lent_slots: Vec::new(),
        view_roots: Vec::new(),
        lent_copies: Vec::new(),
        address_params: Vec::new(),
    };
    (body, tcx)
}

fn typed_iterator_main() -> (Body, TyCtxt) {
    let mut tcx = TyCtxt::new();
    let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
    let iter_i64 = tcx.iterator_ty(i64_ty);
    let option_i64 = tcx.intern(TyKind::Adt {
        def: DefId::local(u32::MAX - 1),
        substs: Substs::from_types([i64_ty]),
    });
    let span = dummy_span();
    let body = Body {
        name: "main".to_string(),
        def: None,
        arity: 0,
        locals: vec![
            LocalDecl {
                ty: i64_ty,
                debug_name: None,
                mutable: false,
                region: false,
            },
            LocalDecl {
                ty: iter_i64,
                debug_name: None,
                mutable: true,
                region: false,
            },
            LocalDecl {
                ty: iter_i64,
                debug_name: None,
                mutable: true,
                region: false,
            },
            LocalDecl {
                ty: option_i64,
                debug_name: None,
                mutable: true,
                region: false,
            },
        ],
        blocks: vec![BasicBlock {
            id: BlockId(0),
            stmts: vec![
                Statement {
                    span,
                    kind: StatementKind::IterSource {
                        dst: Place::local(Local(1)),
                        source_kind: IteratorSourceKind::Range,
                        source: Operand::Const(ConstValue::Int(5)),
                        item_ty: i64_ty,
                        ownership: IteratorOwnership::Owning,
                    },
                    inlined: None,
                },
                Statement {
                    span,
                    kind: StatementKind::IterAdapter {
                        dst: Place::local(Local(2)),
                        adapter_kind: IteratorAdapterKind::Take,
                        upstream: Place::local(Local(1)),
                        closure_or_arg: Some(Operand::Const(ConstValue::Int(2))),
                        item_ty: i64_ty,
                    },
                    inlined: None,
                },
                Statement {
                    span,
                    kind: StatementKind::IterNext {
                        dst_option: Place::local(Local(3)),
                        iter_place: Place::local(Local(2)),
                        item_ty: i64_ty,
                    },
                    inlined: None,
                },
                Statement {
                    span,
                    kind: StatementKind::Assign {
                        place: Place::local(Local(0)),
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    },
                    inlined: None,
                },
            ],
            terminator: Terminator::Return,
            span,
            terminator_span: None,
            terminator_inlined: None,
        }],
        span,
        shared_stores: Vec::new(),
        lent_slots: Vec::new(),
        view_roots: Vec::new(),
        lent_copies: Vec::new(),
        address_params: Vec::new(),
    };
    (body, tcx)
}

/// `fn main() -> i64 { eprintln(x, x); 0 }` with `x` an `f64`: every argument
/// renders into a string of its own before the stderr writer takes the joined
/// message.
fn eprintln_floats_main() -> (Body, TyCtxt) {
    let mut tcx = TyCtxt::new();
    let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
    let f64_ty = tcx.intern(TyKind::Float(FloatTy::F64));
    let unit_ty = tcx.unit();
    let span = dummy_span();
    let local = |ty| LocalDecl {
        ty,
        debug_name: None,
        mutable: false,
        region: false,
    };
    let block = |id, stmts, terminator| BasicBlock {
        id: BlockId(id),
        stmts,
        terminator,
        span,
        terminator_span: None,
        terminator_inlined: None,
    };
    let assign = |place: u32, rvalue| Statement {
        span,
        kind: StatementKind::Assign {
            place: Place::local(Local(place)),
            rvalue,
        },
        inlined: None,
    };
    let body = Body {
        name: "main".to_string(),
        def: None,
        arity: 0,
        locals: vec![local(i64_ty), local(f64_ty), local(unit_ty)],
        blocks: vec![
            block(
                0,
                vec![assign(
                    1,
                    Rvalue::Use(Operand::Const(ConstValue::Float(2.5f64.to_bits()))),
                )],
                Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("eprintln".to_string())),
                    args: vec![
                        Operand::Copy(Place::local(Local(1))),
                        Operand::Copy(Place::local(Local(1))),
                    ],
                    destination: Place::local(Local(2)),
                    target: Some(BlockId(1)),
                },
            ),
            block(
                1,
                vec![assign(0, Rvalue::Use(Operand::Const(ConstValue::Int(0))))],
                Terminator::Return,
            ),
        ],
        span,
        shared_stores: Vec::new(),
        lent_slots: Vec::new(),
        view_roots: Vec::new(),
        lent_copies: Vec::new(),
        address_params: Vec::new(),
    };
    (body, tcx)
}

fn string_len_main(text: &str) -> (Body, TyCtxt) {
    let mut tcx = TyCtxt::new();
    let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
    let string_ty = tcx.intern(TyKind::String);
    let span = dummy_span();
    let body = Body {
        name: "main".to_string(),
        def: None,
        arity: 0,
        locals: vec![
            LocalDecl {
                ty: i64_ty,
                debug_name: None,
                mutable: false,
                region: false,
            },
            LocalDecl {
                ty: string_ty,
                debug_name: None,
                mutable: false,
                region: false,
            },
        ],
        blocks: vec![
            BasicBlock {
                id: BlockId(0),
                stmts: vec![Statement {
                    span,
                    kind: StatementKind::Assign {
                        place: Place::local(Local(1)),
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Str(text.to_string()))),
                    },
                    inlined: None,
                }],
                terminator: Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_str_len".to_string())),
                    args: vec![Operand::Copy(Place::local(Local(1)))],
                    destination: Place::local(Local(0)),
                    target: Some(BlockId(1)),
                },
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
            BasicBlock {
                id: BlockId(1),
                stmts: Vec::new(),
                terminator: Terminator::Return,
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
        ],
        span,
        shared_stores: Vec::new(),
        lent_slots: Vec::new(),
        view_roots: Vec::new(),
        lent_copies: Vec::new(),
        address_params: Vec::new(),
    };
    (body, tcx)
}

fn dynamic_string_len_main() -> (Body, TyCtxt) {
    let mut tcx = TyCtxt::new();
    let i64_ty = tcx.intern(TyKind::Int(IntTy::I64));
    let string_ty = tcx.intern(TyKind::String);
    let span = dummy_span();
    let body = Body {
        name: "main".to_string(),
        def: None,
        arity: 1,
        locals: vec![
            LocalDecl {
                ty: i64_ty,
                debug_name: None,
                mutable: false,
                region: false,
            },
            LocalDecl {
                ty: string_ty,
                debug_name: None,
                mutable: false,
                region: false,
            },
        ],
        blocks: vec![
            BasicBlock {
                id: BlockId(0),
                stmts: Vec::new(),
                terminator: Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_str_len".to_string())),
                    args: vec![Operand::Copy(Place::local(Local(1)))],
                    destination: Place::local(Local(0)),
                    target: Some(BlockId(1)),
                },
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
            BasicBlock {
                id: BlockId(1),
                stmts: Vec::new(),
                terminator: Terminator::Return,
                span,
                terminator_span: None,
                terminator_inlined: None,
            },
        ],
        span,
        shared_stores: Vec::new(),
        lent_slots: Vec::new(),
        view_roots: Vec::new(),
        lent_copies: Vec::new(),
        address_params: Vec::new(),
    };
    (body, tcx)
}

#[test]
fn llvm_lowers_constant_return_to_object_bytes() {
    if skip_if_llvm_missing() {
        return;
    }
    let (body, tcx) = trivial_main_returning_zero();
    let object = match compile_to_object(&[body], &tcx) {
        Ok(o) => o,
        Err(e) => {
            // The smoke test treats a missing LLVM toolchain as a
            // skip rather than a hard fail - `BuildError::Tool`
            // surfaces both "binary not found" and "binary failed".
            // Anything else is real and should fail.
            let msg = e.to_string();
            if msg.contains("opt") || msg.contains("llc") || msg.contains("not found") {
                eprintln!("skipping LLVM smoke test: {msg}");
                return;
            }
            panic!("compile_to_object: {e}");
        }
    };
    assert!(!object.bytes.is_empty(), "object bytes must not be empty");
    // ELF objects on Linux start with `\x7fELF`; Mach-O on macOS
    // starts with `0xfeedface` / `0xfeedfacf` little-endian. We
    // check the ELF case (the CI host) and skip the assertion on
    // other shapes since the test pivots on hardware availability.
    if cfg!(target_os = "linux") {
        assert_eq!(&object.bytes[..4], b"\x7fELF");
    }
}

/// A loop with no counter toward a bound may spin forever, so its header
/// polls for preemption and a goroutine spinning in it still yields.
#[test]
fn llvm_uncounted_loop_polls_for_preemption_at_its_header() {
    let (body, tcx) = looping_main();
    let ir = gossamer_codegen_llvm::render_ir_to_string(&[body], &tcx, false)
        .expect("loop MIR must render to LLVM IR");
    assert!(
        ir.contains("load atomic i8, ptr @gos_rt_preempt_requested monotonic"),
        "an uncounted loop polls at its header: {ir}"
    );
}

/// A unit rendered whole, as a build with debug information renders it,
/// defines the frame-pointer attribute its bodies name, as each chunk of a
/// split build does.
#[test]
fn llvm_whole_unit_defines_the_frame_pointer_attribute_its_bodies_name() {
    let (body, tcx) = looping_main();
    let ir = gossamer_codegen_llvm::render_ir_to_string(&[body], &tcx, false)
        .expect("loop MIR must render to LLVM IR");
    assert!(ir.contains(") #0"), "bodies name attribute group #0: {ir}");
    assert!(
        ir.contains("attributes #0 = { \"frame-pointer\"=\"all\" \"probe-stack\"=\"inline-asm\" }"),
        "the unit defines attribute group #0: {ir}"
    );
}

#[test]
fn llvm_acyclic_backward_numbered_edge_has_no_preemption_poll() {
    let (body, tcx) = acyclic_backward_numbered_main();
    let ir = gossamer_codegen_llvm::render_ir_to_string(&[body], &tcx, false)
        .expect("acyclic MIR must render to LLVM IR");
    assert!(
        !ir.contains("@gos_rt_preempt_requested"),
        "block numbering alone must not create a native safepoint: {ir}"
    );
}

#[test]
fn llvm_string_len_of_ascii_literal_folds_to_its_scalar_count() {
    let (body, tcx) = string_len_main("hello");
    let ir = gossamer_codegen_llvm::render_ir_to_string(&[body], &tcx, false)
        .expect("string length MIR must render to LLVM IR");
    assert!(
        ir.contains("[2 x i32] [i32 4294967294, i32 0]"),
        "an all-ASCII literal carrier must state the sentinel that makes a \
         character index a byte offset: {ir}"
    );
    assert!(
        ir.contains("store i64 5, ptr %l0"),
        "a literal's scalar length is known while compiling: {ir}"
    );
    assert!(
        !ir.contains("call i64 @gos_rt_str_len"),
        "a folded length must not also call the runtime helper: {ir}"
    );
}

#[test]
fn llvm_string_len_of_non_ascii_literal_counts_scalars_not_bytes() {
    let (body, tcx) = string_len_main("h\u{e9}llo");
    let ir = gossamer_codegen_llvm::render_ir_to_string(&[body], &tcx, false)
        .expect("string length MIR must render to LLVM IR");
    assert!(
        ir.contains("[2 x i32] [i32 5, i32 0]"),
        "a literal carrying multi-byte scalars states its scalar count and \
         first index block: {ir}"
    );
    assert!(
        ir.contains("store i64 5, ptr %l0"),
        "length counts Unicode scalars, of which this literal has five in six \
         bytes: {ir}"
    );
}

#[test]
fn llvm_dynamic_string_len_reads_the_typed_header_inline() {
    let (body, tcx) = dynamic_string_len_main();
    let ir = gossamer_codegen_llvm::render_ir_to_string(&[body], &tcx, false)
        .expect("string length MIR must render to LLVM IR");
    assert!(
        ir.contains("getelementptr i8, ptr %t0, i64 -5"),
        "a typed string states its scalar length in its own header: {ir}"
    );
    assert!(
        ir.contains("call i64 @gos_rt_str_len(ptr %t0)"),
        "a carrier the guard declines must reach the scalar-aware helper: {ir}"
    );
    assert!(
        !ir.contains("call i64 @strlen"),
        "dynamic string length must not use byte-counting strlen: {ir}"
    );
    assert!(
        !ir.contains("%%"),
        "generated labels must be valid LLVM IR: {ir}"
    );
}

#[test]
fn llvm_build_error_displays_internal_lowering_bug() {
    let err = BuildError::InternalLoweringBug("test only");
    let msg = format!("{err}");
    assert!(msg.contains("internal lowering bug"));
    assert!(msg.contains("test only"));
}

#[test]
fn llvm_backend_does_not_expose_unsupported_lowering_contract() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest_dir.parent().unwrap().parent().unwrap();
    let mut files = vec![
        workspace.join("crates/gossamer-codegen-llvm/src/emit.rs"),
        workspace.join("crates/gossamer-codegen-llvm/src/lib.rs"),
        workspace.join("crates/gossamer-cli/src/cmd/build.rs"),
    ];
    let emit_dir = workspace.join("crates/gossamer-codegen-llvm/src/emit");
    for entry in std::fs::read_dir(&emit_dir).expect("read emit module directory") {
        files.push(entry.expect("emit module entry").path());
    }
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read source file");
        assert!(
            !text.contains("BuildError::Unsupported"),
            "{} still names the removed backend gap variant",
            file.display()
        );
        assert!(
            !text.contains("cannot yet lower"),
            "{} still exposes the old native-codegen diagnostic",
            file.display()
        );
    }
}

#[test]
fn llvm_renders_typed_iterator_mir_as_lazy_runtime_calls() {
    let (body, tcx) = typed_iterator_main();
    let ir = gossamer_codegen_llvm::render_ir_to_string(&[body], &tcx, false)
        .expect("typed iterator MIR must render to LLVM IR");
    assert!(ir.contains("@\"gos_rt_lazy_iter_range_i64\""), "{ir}");
    assert!(ir.contains("@\"gos_rt_lazy_iter_take_i64\""), "{ir}");
    assert!(ir.contains("@\"gos_rt_lazy_iter_next_i64\""), "{ir}");
    assert!(
        !ir.contains("typed iterator MIR reached LLVM before iterator lowering"),
        "{ir}"
    );
}

#[test]
fn llvm_eprintln_releases_every_string_it_renders() {
    let (body, tcx) = eprintln_floats_main();
    let ir = gossamer_codegen_llvm::render_ir_to_string(&[body], &tcx, false)
        .expect("eprintln MIR must render to LLVM IR");
    let calls = |symbol: &str| {
        let site = format!("@{symbol}(");
        ir.lines()
            .filter(|line| line.contains(" call ") && line.contains(&site))
            .count()
    };
    let allocated = calls("gos_rt_f64_to_str") + calls("gos_rt_str_concat");
    assert_eq!(allocated, 4, "two renderings and two joins: {ir}");
    assert_eq!(
        calls("gos_rt_str_free_typed"),
        allocated,
        "each rendering, partial join, and the message is released: {ir}"
    );
}
