#![allow(clippy::too_many_lines, clippy::wildcard_imports)]
use super::*;

impl<'tcx> FnBuilder<'tcx> {
    pub(crate) fn compile_block(&mut self, block: &HirBlock) -> RuntimeResult<BlockResult> {
        self.compile_block_inner(block, false)
    }

    /// Compiles a block whose tail value is discarded (a loop body or a
    /// statement-position block). The tail is compiled in statement
    /// context, so a discardable in-place mutation (`v.push(x)`) lowers
    /// to its dedicated op rather than the value-returning builtin path.
    pub(crate) fn compile_loop_body(&mut self, body: &HirExpr) -> RuntimeResult<()> {
        if let HirExprKind::Block(block) = &body.kind {
            self.compile_block_inner(block, true)?;
        } else {
            self.compile_expr_discarded(body)?;
        }
        Ok(())
    }

    pub(crate) fn compile_block_inner(
        &mut self,
        block: &HirBlock,
        tail_discarded: bool,
    ) -> RuntimeResult<BlockResult> {
        self.push_scope();
        self.defer_stack.push(Vec::new());
        let inherited = self
            .inherited_last_uses
            .take_if(|(whose, _)| std::ptr::eq(*whose, block))
            .map_or_else(Vec::new, |(_, names)| names);
        let clear_after_stmt = crate::compile::consume::block_last_use_clears(block, &inherited);
        let mut diverges = false;
        // The first register of the last statement a cleanup point follows.
        let mut statement_start: Option<Reg> = None;
        for (idx, stmt) in block.stmts.iter().enumerate() {
            let register_mark = self.register_mark();
            match cleanup_op(stmt) {
                Some(CleanupOp::Drain) => {
                    if let Some(start) = statement_start.take() {
                        self.clear_statement_temps(start);
                    }
                }
                Some(CleanupOp::Release) => {}
                None => statement_start = Some(register_mark.0),
            }
            self.inherited_last_uses = statement_block(stmt)
                .zip(clear_after_stmt.get(idx))
                .map(|(inner, names)| (std::ptr::from_ref(inner), names.clone()));
            if self.compile_stmt(stmt)? {
                diverges = true;
            }
            self.inherited_last_uses = None;
            if !diverges && let Some(names) = clear_after_stmt.get(idx) {
                self.emit_last_use_clears(names);
            }
            // Expression and goroutine statements cannot introduce a local
            // visible to a later statement. Spawn/call/container operations
            // clone or transfer every escaping value before the instruction
            // completes, so their compiler temporaries are dead here.
            if !diverges && matches!(&stmt.kind, HirStmtKind::Expr { .. }) {
                self.restore_register_mark(register_mark);
            }
        }
        let result = if diverges {
            BlockResult::Diverges
        } else if let Some(tail) = &block.tail {
            // A discarded tail (loop body / statement-position block) is
            // compiled in statement context: an assignment lowers to its
            // store and an in-place Vec mutation to its dedicated op, so
            // neither leaves the dead `LoadConst(Unit)` its expression form
            // would yield - the per-iteration unit nothing reads.
            if tail_discarded {
                let tail_start = self.register_mark().0;
                self.compile_expr_discarded(tail)?;
                // `match s.pool { Some(h) => .. }` ending a loop body: the
                // registers it used are cleared before the block's defers,
                // so their cleanup point sees the value released, as on the
                // compiled tiers.
                if self.tcx.has_cleanup_types() {
                    self.clear_statement_temps(tail_start);
                }
                BlockResult::Unit
            } else {
                let reg = self.compile_expr(tail)?;
                let reg = self.detach_from_pending_defers(reg);
                BlockResult::ValueIn(self.detach_scope_result(reg))
            }
        } else {
            BlockResult::Unit
        };
        // Block-scoped `defer`: on a normal (non-diverging) exit, run this
        // block's deferred expressions LIFO after its value is computed. A
        // diverging block already emitted the pending frames at the
        // `return` / `break` / `continue` edge via `emit_defers_above`, so
        // it must not re-emit here. Deferred expressions allocate fresh
        // registers, so the result register stays intact.
        if !diverges && let Some(frame_idx) = self.defer_stack.len().checked_sub(1) {
            self.emit_defer_frame(frame_idx)?;
            self.finish_defer_edge()?;
        }
        self.pop_defer_frame()?;
        if !diverges {
            let kept = match result {
                BlockResult::ValueIn(reg) => Some(reg),
                _ => None,
            };
            self.clear_scope_bindings(kept);
            // A binding the compiled tiers empty where a `match` takes its
            // payload apart is given back here, so the cleanups it held run
            // at the block's end, where theirs do.
            if self.binds_cleanup_carrier(block) {
                self.emit_cleanup_point(block.span)?;
            }
        }
        self.pop_scope();
        Ok(result)
    }

    /// Releases what the innermost scope's bindings hold as the scope ends,
    /// as the compiled tiers release a block's locals at its end: a value
    /// whose release the program can observe, such as a channel's last
    /// `Receiver`, is released here rather than when the frame ends. The
    /// block's own answer in `kept` and a reference alias's register, which
    /// is the referent's, stay as they are.
    fn clear_scope_bindings(&mut self, kept: Option<Reg>) {
        let Some(scope) = self.scopes.last() else {
            return;
        };
        let mut regs: Vec<Reg> = scope
            .locals
            .iter()
            .filter(|(name, typed)| {
                typed.kind == RegKind::Value
                    && !scope.reference_bindings.contains(*name)
                    && Some(typed.reg) != kept
                    && !self.reference_alias_regs.contains(&typed.reg)
            })
            .map(|(_, typed)| typed.reg)
            .collect();
        regs.sort_unstable();
        regs.dedup();
        for reg in regs {
            self.emit(Op::ClearRegs {
                start: reg,
                count: 1,
            });
        }
    }

    /// Whether `block` binds an `Option` or `Result` whose type holds a
    /// cleanup.
    fn binds_cleanup_carrier(&self, block: &HirBlock) -> bool {
        block.stmts.iter().any(|stmt| {
            matches!(&stmt.kind, HirStmtKind::Let { pattern, .. }
                if self.tcx.is_two_word_value(pattern.ty) && self.tcx.is_scope_bound(pattern.ty))
        })
    }

    /// `__gos_run_cleanups()`.
    fn emit_cleanup_point(&mut self, span: gossamer_lex::Span) -> RuntimeResult<()> {
        let Some(unit) = self.tcx.unit_interned() else {
            return Ok(());
        };
        let callee = HirExpr {
            id: gossamer_hir::HirId(u32::MAX),
            span,
            ty: unit,
            kind: HirExprKind::Path {
                segments: vec![gossamer_ast::Ident::new("__gos_run_cleanups")],
                def: None,
            },
        };
        self.compile_call_ex(&callee, &[], unit)?;
        Ok(())
    }

    /// A register of its own for a value about to leave its blocks, when
    /// `reg` is a binding's and a pending deferred expression may release
    /// that binding before the value is read.
    pub(crate) fn detach_from_pending_defers(&mut self, reg: Reg) -> Reg {
        let deferred = self.defer_stack.iter().any(|frame| !frame.is_empty());
        let bound = self
            .scopes
            .iter()
            .flat_map(|scope| scope.locals.values())
            .any(|typed| typed.kind == RegKind::Value && typed.reg == reg);
        if !deferred || !bound {
            return reg;
        }
        let out = self.alloc_reg();
        self.emit(Op::Move { dst: out, src: reg });
        out
    }

    /// Empties the registers at or above `start` that hold no binding and no
    /// capture cell: the temporaries of the statements before a cleanup
    /// point, which the compiled tiers have given back by then. They are
    /// emptied from the highest down, newest first.
    fn clear_statement_temps(&mut self, start: Reg) {
        let bound: std::collections::HashSet<Reg> = self
            .scopes
            .iter()
            .flat_map(|scope| scope.locals.values())
            .filter(|typed| typed.kind == RegKind::Value)
            .map(|typed| typed.reg)
            .chain(self.reference_alias_regs.iter().copied())
            .chain(
                self.capture_cells
                    .iter()
                    .flat_map(|&(home, cell)| [home, cell]),
            )
            .collect();
        let end = self.max_reg.max(self.next_reg);
        let mut reg = end;
        while reg > start {
            if bound.contains(&(reg - 1)) {
                reg -= 1;
                continue;
            }
            let run_end = reg;
            while reg > start && !bound.contains(&(reg - 1)) {
                reg -= 1;
            }
            self.emit(Op::ClearRegs {
                start: reg,
                count: run_end - reg,
            });
        }
    }

    fn emit_last_use_clears(&mut self, names: &[String]) {
        for name in names {
            let Some(typed) = self.lookup_local(name) else {
                continue;
            };
            if typed.kind == RegKind::Value && !self.reference_alias_regs.contains(&typed.reg) {
                self.emit(Op::ClearRegs {
                    start: typed.reg,
                    count: 1,
                });
            }
        }
    }
}

/// The block a statement is made of, `{ .. }` or `let x = { .. }`, as a
/// `cohort { }` is.
fn statement_block(stmt: &HirStmt) -> Option<&HirBlock> {
    let (HirStmtKind::Let {
        init: Some(expr), ..
    }
    | HirStmtKind::Expr { expr, .. }) = &stmt.kind
    else {
        return None;
    };
    match &expr.kind {
        HirExprKind::Block(block) => Some(block),
        _ => None,
    }
}

/// The cleanup-point operations the HIR places after a statement.
enum CleanupOp {
    /// `__gos_release_binding(x)` or `__gos_release_answered(x)`.
    Release,
    /// `__gos_run_cleanups()`.
    Drain,
}

fn cleanup_op(stmt: &HirStmt) -> Option<CleanupOp> {
    let HirStmtKind::Expr { expr, .. } = &stmt.kind else {
        return None;
    };
    let HirExprKind::Call { callee, .. } = &expr.kind else {
        return None;
    };
    let HirExprKind::Path { segments, .. } = &callee.kind else {
        return None;
    };
    match segments.as_slice() {
        [only] if only.name == "__gos_run_cleanups" => Some(CleanupOp::Drain),
        [only] if only.name == "__gos_release_binding" || only.name == "__gos_release_answered" => {
            Some(CleanupOp::Release)
        }
        _ => None,
    }
}

#[cfg(test)]
mod elide_unit_load_tests {
    use std::collections::{HashMap, HashSet};

    use gossamer_hir::{HirExprKind, HirFn, HirItemKind, lower_source_file};
    use gossamer_lex::SourceMap;
    use gossamer_parse::{parse_source_file, synthesize_entry_main};
    use gossamer_resolve::resolve_source_file;
    use gossamer_types::{TyCtxt, typecheck_source_file};

    use crate::bytecode::{FnChunk, Op};
    use crate::value::Value;

    /// Compiles a single named function from `source` to its bytecode
    /// chunk, driving the full front-end with an empty compile context
    /// (no struct layouts / inlinable wrappers / consts).
    fn compile_named(source: &str, fn_name: &str) -> (FnChunk, HirFn) {
        compile_named_with(source, fn_name, false)
    }

    /// [`compile_named`] with the program's `&mut self` methods known, as a
    /// load gives them to every body.
    fn compile_named_with_mut_self(source: &str, fn_name: &str) -> (FnChunk, HirFn) {
        compile_named_with(source, fn_name, true)
    }

    fn compile_named_with(source: &str, fn_name: &str, mut_self: bool) -> (FnChunk, HirFn) {
        let mut map = SourceMap::new();
        let file = map.add_file("test.gos", source.to_string());
        let (mut sf, parse_diags) = parse_source_file(source, file);
        assert!(parse_diags.is_empty(), "parse: {parse_diags:?}");
        let entry_diags = synthesize_entry_main(&mut sf);
        assert!(entry_diags.is_empty(), "entry main: {entry_diags:?}");
        let (mut resolutions, _) = resolve_source_file(&sf);
        let _ = gossamer_types::normalize_caller_side_spellings(&mut sf, &mut resolutions);
        let mut tcx = TyCtxt::new();
        let (table, _) = typecheck_source_file(&sf, &resolutions, &mut tcx);
        let program = lower_source_file(&sf, &resolutions, &table, &mut tcx);
        let decl = program
            .items
            .iter()
            .find_map(|item| match &item.kind {
                HirItemKind::Fn(decl) if decl.name.name.as_str() == fn_name => Some(decl.clone()),
                _ => None,
            })
            .expect("named function not found");
        let method_muts = if mut_self {
            super::collect_mut_self_methods(&program)
        } else {
            super::MutSelfMethods::default()
        };
        let chunk = super::compile_fn(
            &decl,
            &tcx,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &super::ConstValues::new(),
            &method_muts,
            &HashSet::new(),
            &super::MutStatics::default(),
            None,
            None,
            None,
            false,
        )
        .expect("compile_fn");
        (chunk, decl)
    }

    /// `true` when `op` loads a `Value::Unit` from the constant pool.
    fn is_unit_load(op: &Op, chunk: &FnChunk) -> bool {
        matches!(op, Op::LoadConst { idx, .. } if matches!(chunk.consts.get(*idx as usize), Some(Value::Unit)))
    }

    /// Index of the loop's back-edge: the jump that targets an earlier
    /// instruction. The loop body is everything before it.
    fn back_edge_idx(chunk: &FnChunk) -> usize {
        chunk
            .instrs
            .iter()
            .enumerate()
            .find_map(|(idx, op)| match op {
                Op::Jump { target } if (*target as usize) < idx => Some(idx),
                _ => None,
            })
            .expect("loop back-edge jump not found")
    }

    #[test]
    fn discarded_flat_vec_swap_uses_allocation_free_opcode() {
        let source = r"
fn flip(mut values: Vec<i64>, a: i64, b: i64) -> i64 {
    values.swap(a, b)
    let _ = values.swap(b, a)
    values[0]
}
";
        let (chunk, _) = compile_named(source, "flip");
        assert_eq!(
            chunk
                .instrs
                .iter()
                .filter(|op| matches!(op, Op::IntArraySwap { .. }))
                .count(),
            2,
            "discarded scalar Vec swap should not allocate a Result: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::VecSwap { .. })),
            "discarded swap used value-producing opcode: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn assignment_tail_in_loop_body_emits_no_dead_unit() {
        let source = r"
fn count(n: i64) -> i64 {
    let mut i = 0
    while i < n {
        i = i + 1
    }
    i
}
";
        let (chunk, decl) = compile_named(source, "count");

        // Precondition: the while body's tail really is the assignment,
        // so this test exercises the discarded-tail path - not the
        // statement path, which already elided the unit.
        let body = decl.body.as_ref().expect("body");
        let while_expr = body
            .block
            .stmts
            .iter()
            .find_map(|stmt| match &stmt.kind {
                gossamer_hir::HirStmtKind::Expr { expr, .. } => match &expr.kind {
                    HirExprKind::While { body, .. } => Some(body.as_ref()),
                    _ => None,
                },
                _ => None,
            })
            .expect("while statement");
        let HirExprKind::Block(while_body) = &while_expr.kind else {
            panic!("while body is not a block");
        };
        let tail = while_body.tail.as_ref().expect("while body tail");
        assert!(
            matches!(tail.kind, HirExprKind::Assign { .. }),
            "expected the loop body tail to be an assignment"
        );

        // The optimization: the compiled loop body (everything before the
        // back-edge jump) contains no dead `LoadConst(Unit)`. Pre-fix the
        // assignment tail materialised one such unit per loop body.
        let back_edge = back_edge_idx(&chunk);
        let units_in_body = chunk.instrs[..back_edge]
            .iter()
            .filter(|op| is_unit_load(op, &chunk))
            .count();
        assert_eq!(
            units_in_body, 0,
            "loop body should emit no dead unit load; chunk: {:?}",
            chunk.instrs
        );

        // The increment itself must survive: removing the dead unit must
        // not remove the `i + 1` add the loop body still needs.
        let has_add = chunk.instrs[..back_edge].iter().any(|op| {
            matches!(
                op,
                Op::AddInt { .. }
                    | Op::AddI64 { .. }
                    | Op::CheckedAddI64 { .. }
                    | Op::ArithImmI64 {
                        kind: crate::bytecode::ImmArithKind::Add,
                        ..
                    }
            )
        });
        assert!(
            has_add,
            "loop body lost its `i + 1` computation; chunk: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn block_value_bound_to_let_still_materialises() {
        // A block whose value IS used (bound to a `let`) must still
        // produce its value, so its tail is not elided.
        let source = r"
fn pick(flag: bool) -> i64 {
    let v = { if flag { 10 } else { 20 } }
    v
}
";
        let (chunk, _) = compile_named(source, "pick");
        // The block tail is an `if`-as-value; a real value register must
        // flow into `v`. The function must end by returning a value, not
        // unit.
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::Return { .. })),
            "value-producing block must return a value; chunk: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn block_clears_value_local_after_last_statement_use() {
        let source = r#"
fn f() {
    let s = "abcdef"
    let n = s.len()
    println("{}", n)
}
"#;
        let (chunk, _) = compile_named(source, "f");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::ClearRegs { count: 1, .. })),
            "expected a statement-level last-use clear; chunk: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn effect_statement_temporaries_reuse_physical_registers() {
        let one = r#"
fn f() {
    println("{}", (1, 2))
}
"#;
        let mut many = String::from("fn f() {\n");
        for _ in 0..24 {
            many.push_str("    println(\"{}\", (1, 2))\n");
        }
        many.push_str("}\n");

        let (one_chunk, _) = compile_named(one, "f");
        let (many_chunk, _) = compile_named(&many, "f");
        assert!(
            many_chunk.register_count <= one_chunk.register_count.saturating_add(2),
            "effect-only statements should share one temporary register span: one={}, many={}, instrs={:?}",
            one_chunk.register_count,
            many_chunk.register_count,
            many_chunk.instrs
        );
    }

    #[test]
    fn top_level_block_clears_value_local_after_last_statement_use() {
        let source = r#"
let s = "abcdef"
let n = s.len()
println("{}", n)
"#;
        let (chunk, _) = compile_named(source, "main");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::ClearRegs { count: 1, .. })),
            "expected top-level statement last-use clear; chunk: {:?}",
            chunk.instrs
        );
    }

    const CANVAS: &str = r"
struct Canvas { pixels: Vec<u8>, width: i64 }
impl Canvas {
    fn put(&mut self, i: i64) {
        self.pixels[i] = 1
    }
}
struct Cx { canvas: Canvas, n: i64 }
";

    #[test]
    fn a_mut_self_call_on_a_local_moves_the_local_and_writes_it_back() {
        let source = format!(
            "{CANVAS}fn f(n: i64) -> u8 {{\n    let mut canvas = Canvas {{ pixels: #[0u8; 8], width: 1 }}\n    canvas.put(n)\n    canvas.pixels[0]\n}}\n"
        );
        let (chunk, _) = compile_named_with_mut_self(&source, "f");
        let moved = chunk.instrs.iter().find_map(|op| match op {
            Op::CellNewMove { src, .. } => Some(*src),
            _ => None,
        });
        let written = chunk.instrs.iter().find_map(|op| match op {
            Op::CellTake { dst, .. } => Some(*dst),
            _ => None,
        });
        assert!(
            moved.is_some() && moved == written,
            "the receiver should move from and return to its home; chunk: {:?}",
            chunk.instrs
        );
    }

    fn takes_receiver_field(source: &str) -> bool {
        let (chunk, _) = compile_named_with_mut_self(source, "f");
        chunk
            .instrs
            .windows(2)
            .any(|pair| matches!(pair, [Op::FieldSet { .. }, Op::CellNewMove { .. }]))
    }

    #[test]
    fn a_mut_self_field_receiver_moves_out_after_arguments_read_its_base() {
        let source = format!(
            "{CANVAS}impl Cx {{\n    fn next(&self) -> i64 {{ self.n + self.canvas.width }}\n}}\nfn f(cx: &mut Cx) {{\n    cx.canvas.put(cx.next())\n}}\n"
        );
        assert!(takes_receiver_field(&source));
    }

    #[test]
    fn a_mut_self_field_receiver_stays_put_when_an_argument_lends_its_base() {
        let source = format!(
            "{CANVAS}fn bump(cx: &mut Cx) -> i64 {{\n    cx.n += 1\n    cx.n\n}}\nfn f() -> i64 {{\n    let mut cx = Cx {{ canvas: Canvas {{ pixels: #[0u8; 8], width: 1 }}, n: 0 }}\n    cx.canvas.put(bump(&mut cx))\n    cx.n\n}}\n"
        );
        assert!(!takes_receiver_field(&source));
    }

    #[test]
    fn a_mut_self_call_on_a_field_clears_its_write_back_temporary() {
        let source = format!("{CANVAS}fn f(cx: &mut Cx, n: i64) {{\n    cx.canvas.put(n)\n}}\n");
        let (chunk, _) = compile_named_with_mut_self(&source, "f");
        let cleared = chunk.instrs.iter().enumerate().any(|(i, op)| {
            matches!(op, Op::FieldSet { value, .. }
            if chunk.instrs[i + 1..].iter().any(|later| {
                matches!(later, Op::ClearRegs { start, count: 1 } if start == value)
            }))
        });
        assert!(
            cleared,
            "the value stored back into the field should leave its temporary; chunk: {:?}",
            chunk.instrs
        );
    }

    fn moves_field_into_cell(source: &str) -> bool {
        let (chunk, _) = compile_named(source, "f");
        chunk
            .instrs
            .windows(2)
            .any(|pair| matches!(pair, [Op::FieldSet { .. }, Op::CellNewMove { .. }]))
    }

    #[test]
    fn a_mut_field_argument_moves_out_beside_reads_of_sibling_fields() {
        let source = r"
struct Rect { x: i64, y: i64 }
struct Canvas { pixels: Vec<u8>, width: i64, clip: Rect }
fn blend(fb: &mut [u8], stride: i64, x: i64) {
    fb[0] = (stride + x) as u8
}
fn f(canvas: &mut Canvas) {
    blend(&mut canvas.pixels, canvas.width * 4, canvas.clip.x)
}
";
        assert!(moves_field_into_cell(source));
    }

    #[test]
    fn a_mut_field_argument_stays_put_when_another_argument_reads_it() {
        let source = r"
struct Canvas { pixels: Vec<u8>, width: i64 }
fn blend(fb: &mut [u8], len: i64) {
    fb[0] = len as u8
}
fn f(canvas: &mut Canvas) {
    blend(&mut canvas.pixels, canvas.pixels.len())
}
";
        assert!(!moves_field_into_cell(source));
    }

    #[test]
    fn a_mut_field_argument_moves_out_of_its_local_for_the_call() {
        let source = r"
struct Canvas { pixels: Vec<u8>, width: i64 }
fn clear(fb: &mut [u8], v: u8) {
    fb[0] = v
}
fn f() -> u8 {
    let mut canvas = Canvas { pixels: #[1u8; 8], width: 1 }
    clear(&mut canvas.pixels, 3)
    canvas.pixels[0]
}
";
        let (chunk, _) = compile_named(source, "f");
        let moved = chunk
            .instrs
            .windows(2)
            .any(|pair| matches!(pair, [Op::FieldSet { .. }, Op::CellNewMove { .. }]));
        assert!(
            moved,
            "the field should leave its struct and move into the cell; chunk: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn a_byte_repeat_in_a_struct_field_builds_packed_bytes() {
        let source = r"
struct Canvas { pixels: Vec<u8>, width: i64 }
fn f(n: i64) -> Canvas {
    Canvas { pixels: #[0u8; n * 4], width: n }
}
";
        let (chunk, _) = compile_named(source, "f");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::BuildByteArrayRepeat { .. })),
            "a `u8` repeat in a field should build packed bytes; chunk: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::BuildArrayRepeat { .. })),
            "a `u8` repeat in a field should not build boxed values; chunk: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn large_float_repeat_uses_runtime_repeat_not_register_expansion() {
        let source = r"
fn f() -> f64 {
    let xs: [f64; 40000] = [0.0; 40000]
    xs[39999]
}
";
        let (chunk, _) = compile_named(source, "f");
        assert!(
            chunk.float_count < 64,
            "large scalar repeat must not reserve one float register per element; \
             float_count={} instrs={:?}",
            chunk.float_count,
            chunk.instrs
        );
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::BuildArrayRepeat { .. })),
            "large scalar repeat should lower to BuildArrayRepeat; chunk: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::BuildFloatVec { count, .. } if *count > 1024)),
            "large scalar repeat must not expand through BuildFloatVec; chunk: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn i64_struct_fields_read_directly_into_integer_registers() {
        let source = r"
struct Cursor { pos: i64, limit: i64 }
fn advance(c: Cursor) -> i64 { c.pos + c.limit }
";
        let (chunk, _) = compile_named(source, "advance");
        let typed_reads = chunk
            .instrs
            .iter()
            .filter(|op| matches!(op, Op::FieldGetI64 { .. } | Op::FieldGetI64ByOffset { .. }))
            .count();
        assert_eq!(
            typed_reads, 2,
            "both i64 fields should bypass boxed Value reads: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::UnboxI64 { .. })),
            "typed field reads must not be followed by UnboxI64: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn two_i64_positional_constructor_skips_generic_struct_call() {
        let source = r"
struct Pair { left: i64, right: i64 }
fn make(a: i64, b: i64) -> Pair { Pair(a, b) }
";
        let (chunk, _) = compile_named(source, "make");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::Struct2I64 { .. })),
            "two-integer positional constructor must use Struct2I64: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk.instrs.iter().any(|op| matches!(op, Op::Call { .. })),
            "direct constructor must not retain a generic call: {:?}",
            chunk.instrs
        );
    }

    /// `Point::new(a, b)` and `Point(a, b)` both carry the struct's
    /// `DefId`, but only the second is a construction. The associated
    /// function must be called, so its body decides the field values.
    #[test]
    fn an_associated_function_is_called_not_treated_as_a_constructor() {
        let source = r"
struct Point { x: i64, y: i64 }
impl Point { fn new(a: i64, b: i64) -> Point { Point { x: a * 10, y: b * 10 } } }
fn build(a: i64, b: i64) -> Point { Point::new(a, b) }
";
        let (chunk, _) = compile_named(source, "build");
        assert!(
            !chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::Struct2I64 { .. })),
            "an associated function must not be packed into a struct: {:?}",
            chunk.instrs
        );
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::Call { .. } | Op::CallGlobal { .. })),
            "the associated function's body must still be called: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn nullary_enum_constructor_skips_generic_call() {
        let source = r"
enum Tree { Leaf, Node(Tree, Tree) }
fn make_leaf() -> Tree { Tree::Leaf }
";
        let (chunk, _) = compile_named(source, "make_leaf");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::LoadGlobal { .. })),
            "nullary constructor should load its canonical sentinel: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk.instrs.iter().any(|op| matches!(op, Op::Call { .. })),
            "nullary constructor must not retain generic dispatch: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn payload_enum_constructor_skips_generic_call() {
        let source = r"
enum Tree { Leaf, Node(Tree, Tree) }
fn node(left: Tree, right: Tree) -> Tree { Tree::Node(left, right) }
";
        let (chunk, _) = compile_named(source, "node");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::BuildVariant2 { .. })),
            "payload constructor should use BuildVariant2: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk.instrs.iter().any(|op| matches!(op, Op::Call { .. })),
            "payload constructor must not retain generic dispatch: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn i64_to_f64_divisor_uses_fused_typed_opcode() {
        let source = r"
fn recip(i: i64) -> f64 {
    1.0 / (i as f64)
}
";
        let (chunk, _) = compile_named(source, "recip");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::DivF64ByI64 { .. })),
            "expected fused DivF64ByI64: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk
                .instrs
                .windows(2)
                .any(|ops| matches!(ops, [Op::IntToFloatF64 { .. }, Op::DivF64 { .. }])),
            "IntToFloatF64 + DivF64 pair should be fused: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn fma_accumulator_does_not_emit_dead_float_move() {
        let source = r"
fn step(a: f64, b: f64, c: f64) -> f64 {
    let mut sum = c
    sum += a * b
    sum
}
";
        let (chunk, _) = compile_named(source, "step");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::MulAddF64 { .. })),
            "expected MulAddF64: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk.instrs.windows(2).any(|ops| matches!(
                ops,
                [
                    Op::MulAddF64 { dst_f, .. } | Op::MulSubF64 { dst_f, .. },
                    Op::MoveF64 { src_f, .. }
                ] if dst_f == src_f
            )),
            "post-FMA MoveF64 should be folded into the fused op: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn local_string_character_pushes_use_in_place_opcode() {
        let source = r"
fn build() -> String {
    let mut s = String::with_capacity(16)
    s.push('a')
    s.push_char('b')
    s.push_byte(33)
    s
}
";
        let (chunk, _) = compile_named(source, "build");
        assert_eq!(
            chunk
                .instrs
                .iter()
                .filter(|op| matches!(op, Op::StrPush { .. }))
                .count(),
            3,
            "all local character pushes should mutate the receiver directly: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn string_byte_checksum_uses_fused_typed_opcode() {
        let source = r"
fn checksum(s: String) -> i64 {
    let mut sum: i64 = 0
    let mut i: i64 = 0
    while i < s.len() {
        sum = sum +% s.byte_at(i)
        i = i +% 1
    }
    sum
}
";
        let (chunk, _) = compile_named(source, "checksum");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::StrByteAtAddI64 { .. })),
            "expected fused StrByteAtAddI64: {:?}",
            chunk.instrs
        );
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::StrLenI64 { .. })),
            "expected typed StrLenI64: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::MethodCall { .. })),
            "string checksum loop should not retain generic method dispatch: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn negative_wrapping_immediate_is_one_typed_opcode() {
        let (chunk, _) = compile_named("fn dec(value: i64) -> i64 { value +% -1 }\n", "dec");
        assert!(
            chunk.instrs.iter().any(|op| matches!(
                op,
                Op::ArithImmI64 {
                    kind: crate::bytecode::ImmArithKind::Add,
                    imm: -1,
                    ..
                }
            )),
            "expected one immediate wrapping add: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::NegI64 { .. })),
            "negative immediate should not materialize a negation: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn integer_parameters_stay_in_the_typed_register_file() {
        let (chunk, _) = compile_named("fn twice(value: i64) -> i64 { value + value }\n", "twice");
        assert_eq!(chunk.i64_params.len(), 1);
        assert!(
            !chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::UnboxI64 { .. })),
            "typed integer parameter should not be repeatedly unboxed: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn last_use_shared_borrow_transfers_aggregate_handle() {
        let source = r"
struct Item { value: i64 }
fn read(item: Item) -> i64 { item.value }
fn consume(item: Item) -> i64 { read(item) }
";
        let (chunk, _) = compile_named(source, "consume");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::MoveConsume { .. })),
            "last-use shared borrow should transfer its aggregate handle: {:?}",
            chunk.instrs
        );
    }

    #[test]
    fn statically_named_function_call_skips_global_load() {
        let source = r"
fn add_one(value: i64) -> i64 { value + 1 }
fn caller(value: i64) -> i64 { add_one(value) }
";
        let (chunk, _) = compile_named(source, "caller");
        assert!(
            chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::CallGlobal { .. })),
            "static function path should use CallGlobal: {:?}",
            chunk.instrs
        );
        assert!(
            !chunk
                .instrs
                .iter()
                .any(|op| matches!(op, Op::LoadGlobal { .. } | Op::Call { .. })),
            "static call must not materialize a callable name: {:?}",
            chunk.instrs
        );
    }
}
