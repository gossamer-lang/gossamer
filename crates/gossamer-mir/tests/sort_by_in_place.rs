#![allow(missing_docs)]

mod common;

use common::lower;
use gossamer_mir::{Body, ConstValue, Operand, Terminator};

fn calls_in(bodies: &[Body], body_name: &str, callee: &str) -> usize {
    bodies
        .iter()
        .find(|body| body.name == body_name)
        .unwrap_or_else(|| panic!("no body {body_name}"))
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                &block.terminator,
                Terminator::Call { callee: Operand::Const(ConstValue::Str(n)), .. } if n == callee
            )
        })
        .count()
}

#[test]
fn a_comparator_reading_another_vector_sorts_in_place() {
    let (bodies, _) = lower(
        "fn f(keys: Vec<i64>) -> i64 {\n let mut order = #[2, 0, 1]\n order.sort_by(|a, b| keys[a] - keys[b])\n order[0]\n}\n",
    );
    assert_eq!(calls_in(&bodies, "f", "gos_rt_vec_sort_by_i64_in_place"), 1);
    assert_eq!(calls_in(&bodies, "f", "gos_rt_vec_sort_by_i64"), 0);
}

#[test]
fn a_comparator_reading_its_receiver_sorts_a_copy() {
    let (bodies, _) = lower(
        "fn f() -> i64 {\n let mut xs = #[3, 1, 2]\n xs.sort_by(|a, b| a - b + xs[0] * 0)\n xs[0]\n}\n",
    );
    assert_eq!(calls_in(&bodies, "f", "gos_rt_vec_sort_by_i64"), 1);
    assert_eq!(calls_in(&bodies, "f", "gos_rt_vec_sort_by_i64_in_place"), 0);
}

#[test]
fn a_comparator_capturing_a_callable_sorts_a_copy() {
    let (bodies, _) = lower(
        "fn f() -> i64 {\n let mut xs = #[3, 1, 2]\n let peek = || xs[0]\n xs.sort_by(|a, b| a - b + peek() * 0)\n xs[0]\n}\n",
    );
    assert_eq!(calls_in(&bodies, "f", "gos_rt_vec_sort_by_i64"), 1);
    assert_eq!(calls_in(&bodies, "f", "gos_rt_vec_sort_by_i64_in_place"), 0);
}

#[test]
fn a_float_comparator_reading_another_vector_sorts_in_place() {
    let (bodies, _) = lower(
        "fn f(w: Vec<f64>) -> f64 {\n let mut xs = #[2.0, 1.0]\n xs.sort_by(|a, b| if a * w[0] < b * w[0] { -1 } else { 1 })\n xs[0]\n}\n",
    );
    assert_eq!(calls_in(&bodies, "f", "gos_rt_vec_sort_by_f64_in_place"), 1);
}
