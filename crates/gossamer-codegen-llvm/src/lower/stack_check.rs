//! The check a body makes of the room left on its stack, and the thunk that
//! calls the body again on a large stack (see `emit::stack_checks`).

use std::fmt::Write as _;

use gossamer_abi::rc::region_bump;

use super::{Lowerer, declare_rt};

/// The attribute that marks the wrapper of a body with a large frame, which
/// has no source position of its own.
pub(crate) const STACK_WRAPPER_ATTRIBUTE: &str = "\"gos-stack-wrapper\"";

/// The suffix of the symbol a wrapped body is emitted as.
pub(crate) const WRAPPED_BODY_SUFFIX: &str = "$deep";

/// A body's signature as the check passes it on.
#[derive(Debug, Clone, Default)]
pub(crate) struct StackSignature {
    /// The return type as the `define` line writes it.
    pub(crate) ret_ty: String,
    /// The emitted symbol, without quotes.
    pub(crate) symbol: String,
    /// Each parameter's type and name, the answer slot included.
    pub(crate) args: Vec<(String, String)>,
    /// Per entry of `args`, whether the body never reads it. Skipping such a
    /// value when switching stacks leaves it unused, so LLVM can remove the
    /// parameter.
    pub(crate) unread: Vec<bool>,
}

impl StackSignature {
    /// The block the arguments and the answer travel in.
    fn pack_ty(&self) -> String {
        let mut fields: Vec<&str> = self.args.iter().map(|(ty, _)| ty.as_str()).collect();
        if self.ret_ty != "void" {
            fields.push(&self.ret_ty);
        }
        if fields.is_empty() {
            fields.push("i64");
        }
        format!("{{ {} }}", fields.join(", "))
    }

    fn call_args(&self, names: impl Fn(usize) -> String) -> String {
        self.args
            .iter()
            .enumerate()
            .map(|(index, (ty, _))| format!("{ty} {}", names(index)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Whether `body` calls code this compiler did not make: a C function or a
/// function of a Rust binding. Such code checks no limit, and may need more
/// stack than a short one keeps in reserve.
pub(crate) fn calls_foreign_code(body: &gossamer_mir::Body) -> bool {
    use gossamer_mir::{ConstValue, Operand, Rvalue, StatementKind, Terminator};

    body.blocks.iter().any(|block| {
        let foreign_call = block.stmts.iter().any(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, .. },
                    ..
                } if gossamer_mir::ForeignCall::parse(name).is_some()
            )
        });
        let binding_call = matches!(
            &block.terminator,
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } if super::lower_call::resolve_external_binding_symbol(name, args.len()).is_some()
        );
        foreign_call || binding_call
    })
}

impl Lowerer<'_> {
    /// Writes the block that hands this call to a large stack: the arguments
    /// go into `%stk.pack`, the runtime runs the body's thunk there, and the
    /// answer comes back through the same block.
    fn emit_large_stack_block(&mut self, signature: &StackSignature, callee: &str) {
        declare_rt(&mut self.runtime_refs, region_bump::LARGE_STACK_CALL_SYMBOL);
        let thunk = format!("@\"{}$large\"", signature.symbol);
        self.out.push_str(&large_stack_block(signature, &thunk));
        self.runtime_refs
            .insert(large_stack_thunk(signature, &thunk, callee));
    }

    /// Reads this thread's stack limit into `%stk.lim`.
    fn emit_stack_limit_load(&mut self) {
        writeln!(
            self.out,
            "  %stk.limp = getelementptr inbounds i8, ptr @\"{}\", i64 {}",
            region_bump::PROGRAM_BLOCK_SYMBOL,
            region_bump::STACK_LIMIT_OFFSET
        )
        .unwrap();
        writeln!(self.out, "  %stk.lim = load i64, ptr %stk.limp, align 8").unwrap();
    }

    /// Ends the entry block of a body that checks its stack: with the frame
    /// made, a stack pointer below the limit sends the call to a large
    /// stack, and any other goes on into the body.
    pub(crate) fn emit_stack_check(&mut self) {
        let signature = self.stack_signature.clone();
        self.emit_stack_limit_load();
        self.runtime_refs
            .insert("declare ptr @llvm.stacksave()".to_string());
        self.runtime_refs
            .insert("declare i1 @llvm.expect.i1(i1, i1)".to_string());
        writeln!(self.out, "  %stk.sp = call ptr @llvm.stacksave()").unwrap();
        writeln!(self.out, "  %stk.at = ptrtoint ptr %stk.sp to i64").unwrap();
        writeln!(self.out, "  %stk.low = icmp ult i64 %stk.at, %stk.lim").unwrap();
        writeln!(
            self.out,
            "  %stk.cold = call i1 @llvm.expect.i1(i1 %stk.low, i1 false)"
        )
        .unwrap();
        writeln!(self.out, "  br i1 %stk.cold, label %stk.large, label %bb0").unwrap();
        // The block that packs the arguments lives in a function of its own:
        // an argument block here would keep this body's recursive calls from
        // becoming loops.
        declare_rt(&mut self.runtime_refs, region_bump::LARGE_STACK_CALL_SYMBOL);
        let (ret_ty, symbol) = (&signature.ret_ty, &signature.symbol);
        let thunk = format!("@\"{symbol}$large\"");
        let grow = format!("@\"{symbol}$grow\"");
        let body = format!("@\"{symbol}\"");
        self.runtime_refs
            .insert(large_stack_thunk(&signature, &thunk, &body));
        let params = signature.call_args(|index| signature.args[index].1.clone());
        self.runtime_refs.insert(format!(
            "define internal {ret_ty} {grow}({params}) #0 noinline cold {{\nentry:\n  \
             %stk.pack = alloca {}, align 16\n  br label %stk.large\n{}}}",
            signature.pack_ty(),
            large_stack_block(&signature, &thunk)
        ));
        writeln!(self.out, "stk.large:").unwrap();
        if ret_ty == "void" {
            writeln!(self.out, "  call void {grow}({params})").unwrap();
        } else {
            writeln!(self.out, "  %stk.r = call {ret_ty} {grow}({params})").unwrap();
        }
        // The call above entered the body a second time, which pushed and
        // popped a frame of its own; this one's is dropped here.
        self.emit_stack_frame_pop();
        if ret_ty == "void" {
            writeln!(self.out, "  ret void").unwrap();
        } else {
            writeln!(self.out, "  ret {ret_ty} %stk.r").unwrap();
        }
    }

    /// Writes the function a body with a large frame is reached through. On
    /// a short stack it hands the call to a large one before the body's frame
    /// exists; anywhere else it calls the body, which follows under its own
    /// symbol.
    pub(crate) fn emit_stack_wrapper(&mut self, ret_ext: &str, params: &str) {
        let signature = self.stack_signature.clone();
        let (ret_ty, symbol) = (&signature.ret_ty, &signature.symbol);
        writeln!(
            self.out,
            "define {ret_ext}{ret_ty} @\"{symbol}\"({params}) #0 {STACK_WRAPPER_ATTRIBUTE} {{"
        )
        .unwrap();
        writeln!(self.out, "entry:").unwrap();
        writeln!(
            self.out,
            "  %stk.pack = alloca {}, align 16",
            signature.pack_ty()
        )
        .unwrap();
        self.emit_stack_limit_load();
        writeln!(self.out, "  %stk.short = icmp ne i64 %stk.lim, 0").unwrap();
        writeln!(
            self.out,
            "  br i1 %stk.short, label %stk.large, label %stk.deep"
        )
        .unwrap();
        let body = format!("@\"{symbol}{WRAPPED_BODY_SUFFIX}\"");
        self.emit_large_stack_block(&signature, &body);
        writeln!(self.out, "stk.deep:").unwrap();
        let args = signature.call_args(|index| signature.args[index].1.clone());
        if ret_ty == "void" {
            writeln!(self.out, "  tail call void {body}({args})").unwrap();
            writeln!(self.out, "  ret void").unwrap();
        } else {
            writeln!(self.out, "  %stk.d = tail call {ret_ty} {body}({args})").unwrap();
            writeln!(self.out, "  ret {ret_ty} %stk.d").unwrap();
        }
        writeln!(self.out, "}}").unwrap();
    }
}

/// The block `stk.large`: the arguments go into `%stk.pack`, the runtime
/// runs `thunk` on a large stack, and the answer is read back and returned.
fn large_stack_block(signature: &StackSignature, thunk: &str) -> String {
    let pack_ty = signature.pack_ty();
    let mut text = String::from("stk.large:\n");
    for (index, (ty, name)) in signature.args.iter().enumerate() {
        if signature.unread[index] {
            continue;
        }
        let _ = writeln!(
            text,
            "  %stk.a{index} = getelementptr inbounds {pack_ty}, ptr %stk.pack, i32 0, i32 {index}"
        );
        let _ = writeln!(text, "  store {ty} {name}, ptr %stk.a{index}");
    }
    let _ = writeln!(
        text,
        "  call void @{}(ptr {thunk}, ptr %stk.pack)",
        region_bump::LARGE_STACK_CALL_SYMBOL
    );
    if signature.ret_ty == "void" {
        text.push_str("  ret void\n");
    } else {
        let at = signature.args.len();
        let _ = writeln!(
            text,
            "  %stk.rp = getelementptr inbounds {pack_ty}, ptr %stk.pack, i32 0, i32 {at}"
        );
        let _ = writeln!(text, "  %stk.r = load {}, ptr %stk.rp", signature.ret_ty);
        let _ = writeln!(text, "  ret {} %stk.r", signature.ret_ty);
    }
    text
}

/// The function the runtime runs on the large stack: it unpacks the
/// arguments, calls `callee`, and stores the answer.
fn large_stack_thunk(signature: &StackSignature, thunk: &str, callee: &str) -> String {
    let pack_ty = signature.pack_ty();
    let mut text = format!("define internal void {thunk}(ptr %pack) #0 {{\nentry:\n");
    for (index, (ty, _)) in signature.args.iter().enumerate() {
        if signature.unread[index] {
            continue;
        }
        let _ = writeln!(
            text,
            "  %p{index} = getelementptr inbounds {pack_ty}, ptr %pack, i32 0, i32 {index}"
        );
        let _ = writeln!(text, "  %a{index} = load {ty}, ptr %p{index}");
    }
    let args = signature.call_args(|index| {
        if signature.unread[index] {
            "poison".to_string()
        } else {
            format!("%a{index}")
        }
    });
    if signature.ret_ty == "void" {
        let _ = writeln!(text, "  call void {callee}({args})");
    } else {
        let at = signature.args.len();
        let _ = writeln!(text, "  %r = call {} {callee}({args})", signature.ret_ty);
        let _ = writeln!(
            text,
            "  %rp = getelementptr inbounds {pack_ty}, ptr %pack, i32 0, i32 {at}"
        );
        let _ = writeln!(text, "  store {} %r, ptr %rp", signature.ret_ty);
    }
    text.push_str("  ret void\n}");
    text
}
