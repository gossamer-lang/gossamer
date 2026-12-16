#![allow(missing_docs)]

// A struct payload unpacked at its carrier's last read takes the payload's
// fields over instead of retaining each one.

mod common;

use common::lower;
use gossamer_mir::{Rvalue, StatementKind};

const CONN: &str = "use std::sync\n\
    struct Conn {\n inbox: Vec<u8>\n label: String\n pos: i64\n}\n";

fn takes_in(source: &str, func: &str) -> usize {
    let (bodies, _tcx) = lower(&format!("{CONN}{source}"));
    let body = bodies
        .iter()
        .find(|body| body.name == func)
        .unwrap_or_else(|| panic!("no body {func}"));
    body.blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_option_slot_take",
                        ..
                    },
                    ..
                }
            )
        })
        .count()
}

#[test]
fn a_received_struct_unpacked_at_the_carriers_last_read_takes_its_fields() {
    let source = "fn f(tx: sync::Sender<Conn>, rx: sync::Receiver<Conn>, n: i64) -> i64 {\n\
        let mut total = 0\n\
        for _ in 0..n {\n\
        let Some(mut c) = rx.recv() else { return total }\n\
        c.inbox.push(1)\n\
        total += c.inbox.len()\n\
        tx.send(c)\n\
        }\n\
        total\n}\n";
    assert_eq!(takes_in(source, "f"), 1);
}

#[test]
fn a_carrier_read_after_its_payload_is_unpacked_keeps_its_fields() {
    let source = "fn f(tx: sync::Sender<Conn>, rx: sync::Receiver<Conn>, n: i64) -> i64 {\n\
        let mut total = 0\n\
        for _ in 0..n {\n\
        let o = rx.recv()\n\
        if let Some(mut c) = o {\n c.inbox.push(1)\n total += c.inbox.len()\n tx.send(c)\n }\n\
        if o.is_some() { total += 1 }\n\
        }\n\
        total\n}\n";
    assert_eq!(takes_in(source, "f"), 0);
}

#[test]
fn a_carrier_unpacked_at_its_last_read_in_a_loop_takes_its_fields() {
    let source = "fn f(tx: sync::Sender<Conn>, rx: sync::Receiver<Conn>, n: i64) -> i64 {\n\
        let mut total = 0\n\
        for _ in 0..n {\n\
        let o = rx.recv()\n\
        if let Some(mut c) = o {\n c.inbox.push(1)\n total += c.inbox.len()\n tx.send(c)\n }\n\
        }\n\
        total\n}\n";
    assert_eq!(takes_in(source, "f"), 1);
}
