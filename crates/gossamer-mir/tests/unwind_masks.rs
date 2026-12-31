#![allow(missing_docs)]

// A fault releases exactly what is pending where it happens, through mask
// words the body writes before each call. A run of calls with the same values
// pending writes them once, not again in every block the run passes through;
// only an exit that holds different values writes them again.

mod common;

use common::lower;
use gossamer_mir::{
    ConstValue, Operand, Rvalue, StatementKind, UNWIND_RELEASES_NAME, add_unwind_releases,
};

const SOURCE: &str = r#"
fn step(n: i64) -> Result<i64, String> {
    if n < 0 { Err(f"negative {n}") } else { Ok(n + 1) }
}

fn journey(name: String) -> Result<i64, String> {
    let greeting = f"hello {name}"
    let farewell = f"goodbye {name}"
    let s0 = step(0)?
    let s1 = step(1)?
    let s2 = step(2)?
    let s3 = step(3)?
    let s4 = step(4)?
    let s5 = step(5)?
    let s6 = step(6)?
    let s7 = step(7)?
    let s8 = step(8)?
    let s9 = step(9)?
    let s10 = step(10)?
    let s11 = step(11)?
    let s12 = step(12)?
    let s13 = step(13)?
    let s14 = step(14)?
    let s15 = step(15)?
    let s16 = step(16)?
    let s17 = step(17)?
    let s18 = step(18)?
    let s19 = step(19)?
    let s20 = step(20)?
    let s21 = step(21)?
    let s22 = step(22)?
    let s23 = step(23)?
    let s24 = step(24)?
    let s25 = step(25)?
    let s26 = step(26)?
    let s27 = step(27)?
    let s28 = step(28)?
    let s29 = step(29)?
    let s30 = step(30)?
    let s31 = step(31)?
    let s32 = step(32)?
    let s33 = step(33)?
    let s34 = step(34)?
    let s35 = step(35)?
    let s36 = step(36)?
    let s37 = step(37)?
    let s38 = step(38)?
    let s39 = step(39)?
    println(f"{greeting} {farewell}")
    Ok(s0 + s1 + s2 + s3 + s4 + s5 + s6 + s7 + s8 + s9 + s10 + s11 + s12 + s13 + s14 + s15 + s16 + s17 + s18 + s19 + s20 + s21 + s22 + s23 + s24 + s25 + s26 + s27 + s28 + s29 + s30 + s31 + s32 + s33 + s34 + s35 + s36 + s37 + s38 + s39)
}

fn main() {
    let _ = journey("x")
}
"#;

#[test]
fn a_run_of_calls_holding_the_same_values_writes_the_masks_once() {
    let (mut bodies, tcx) = lower(SOURCE);
    let body = bodies
        .iter_mut()
        .find(|body| body.name == "journey")
        .expect("no body journey");
    add_unwind_releases(body, &tcx, false);
    let masks: Vec<usize> = body
        .locals
        .iter()
        .enumerate()
        .filter(|(_, decl)| {
            decl.debug_name.as_ref().is_some_and(|ident| {
                ident.name.starts_with(UNWIND_RELEASES_NAME) && !ident.name.contains("chosen")
            })
        })
        .map(|(index, _)| index)
        .collect();
    assert!(
        !masks.is_empty(),
        "the body has nothing to release on a fault"
    );
    let constant_writes = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Const(_)) }
                if place.projection.is_empty() && masks.contains(&(place.local.0 as usize)))
        })
        .count();
    // Each `?` leaves through a block with nothing pending, which writes the
    // masks once; the run of calls between them writes nothing.
    assert!(
        constant_writes < 60,
        "{constant_writes} mask writes for 40 calls holding the same two strings"
    );
}

/// The constants a body writes to its cleanup masks.
fn mask_constants(source: &str, function: &str) -> Vec<i128> {
    let (mut bodies, tcx) = lower(source);
    let body = bodies
        .iter_mut()
        .find(|body| body.name == function)
        .expect("the function was not lowered");
    add_unwind_releases(body, &tcx, false);
    let masks: Vec<u32> = (0..)
        .zip(&body.locals)
        .filter(|(_, decl)| {
            decl.debug_name.as_ref().is_some_and(|ident| {
                ident.name.starts_with(UNWIND_RELEASES_NAME) && !ident.name.contains("chosen")
            })
        })
        .map(|(index, _)| index)
        .collect();
    body.blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(value))),
            } if place.projection.is_empty() && masks.contains(&place.local.0) => Some(*value),
            _ => None,
        })
        .collect()
}

#[test]
fn a_returned_copy_is_not_released_before_it_is_counted() {
    // `second` is copied to the return slot early, and that copy is counted
    // only at the return. A panic in between releases `second` alone: its
    // list and its map, two bits of the mask.
    let source = r#"
struct Row { names: Vec<String>, seen: Map<i64, String> }
fn row(n: i64) -> Row { Row { names: #["a"], seen: {n: "b"} } }
fn stop(n: i64) { if n == 0 { panic("stop") } }
fn moved(n: i64) -> Row {
    let first = row(n)
    let second = first
    stop(n)
    second
}
fn main() { println(moved(1).names.len()) }
"#;
    let most = mask_constants(source, "moved")
        .into_iter()
        .map(i128::count_ones)
        .max();
    assert_eq!(most, Some(2));
}
