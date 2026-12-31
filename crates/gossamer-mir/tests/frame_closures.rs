#![allow(missing_docs)]

// A closure that captures plain values and is only called where it is made
// needs no heap block. One that leaves its function, or captures a list, does.

mod common;

use common::lower;
use gossamer_mir::{ConstValue, Operand, Rvalue, StatementKind, Terminator};

/// How many heap blocks `function` allocates.
fn allocations(source: &str, function: &str) -> usize {
    let (bodies, _) = lower(source);
    let body = bodies
        .iter()
        .find(|body| body.name == function)
        .expect("the function was not lowered");
    let allocates = |name: &str| name == "gos_rc_alloc";
    body.blocks
        .iter()
        .map(|block| {
            let calls = matches!(&block.terminator, Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)), ..
            } if allocates(name));
            let intrinsics = block
                .stmts
                .iter()
                .filter(|stmt| {
                    matches!(&stmt.kind, StatementKind::Assign {
                        rvalue: Rvalue::CallIntrinsic { name, .. }, ..
                    } if allocates(name))
                })
                .count();
            usize::from(calls) + intrinsics
        })
        .sum()
}

#[test]
fn a_local_closure_over_numbers_allocates_nothing() {
    let source = r"
fn digits(n: i64) -> i64 {
    let digit = |shift: i64| (n >> shift) & 15
    digit(0) + digit(4)
}
fn main() { println(digits(77)) }
";
    assert_eq!(allocations(source, "digits"), 0);
}

#[test]
fn a_returned_closure_is_allocated() {
    let source = r"
fn adder(n: i64) -> Fn(i64) -> i64 { |x: i64| x + n }
fn main() { println(adder(2)(3)) }
";
    assert_eq!(allocations(source, "adder"), 1);
}
