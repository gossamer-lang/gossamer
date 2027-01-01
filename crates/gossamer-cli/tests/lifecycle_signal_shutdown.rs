//! `lifecycle::await_shutdown()` returns on SIGTERM and SIGINT, so the
//! statements after it - the drain - run and the program exits normally, on
//! the VM and natively, with or without an HTTP server serving beside it. A
//! signal is handled from `lifecycle::ready()` on, so one that arrives while
//! the program is still on its way to the wait drains as well.

#![cfg(unix)]
#![allow(missing_docs)]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

// The signal is sent once `ready` is printed, so it arrives during the
// sleep, after readiness and before the wait.
const WAITER: &str = r#"
use std::{lifecycle, time}

fn main() {
    lifecycle::ready()
    println("ready")
    time::sleep(time::Duration::from_millis(300))
    lifecycle::await_shutdown()
    println("drained")
}
"#;

// Readiness comes before the address is printed, so a signal sent once the
// address is read finds the shutdown sequence in place.
const SERVER: &str = r#"
use std::{errors, http, lifecycle}

fn hello(_r: http::Request) -> Result<http::Response, errors::Error> {
    Ok(http::Response::text(200, "hi"))
}

fn main() {
    let s = http::Server::new()
    if let Err(e) = s.listen("127.0.0.1:0") {
        panic(f"listen: {e}")
    }
    lifecycle::ready()
    println(s.addr())
    spawn(|| s.serve(hello))
    lifecycle::await_shutdown()
    println("drained")
}
"#;

fn scratch(tag: &str, program: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("gos-lifecycle-signal-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    std::fs::write(dir.join("main.gos"), program).expect("write the program");
    dir
}

fn native(dir: &Path) -> Command {
    let out = Command::new(env!("CARGO_BIN_EXE_gos"))
        .args(["build", "--out-dir"])
        .arg(dir)
        .arg(dir.join("main.gos"))
        .output()
        .expect("run gos build");
    assert!(
        out.status.success(),
        "gos build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Command::new(common::native_executable(dir, "main"))
}

fn vm(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gos"));
    command.arg("run").arg(dir.join("main.gos"));
    command
}

/// Starts `command`, waits for its first line, lets `ready` act on it, sends
/// `signal`, and answers the exit status and the rest of the output.
fn signal_after_first_line(
    mut command: Command,
    signal: i32,
    ready: impl FnOnce(&str),
) -> (std::process::ExitStatus, String) {
    let mut child: Child = command
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn the program");
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut first = String::new();
    stdout.read_line(&mut first).expect("read the first line");
    ready(first.trim());
    let sent = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(child.id().to_string())
        .status()
        .expect("run kill");
    assert!(sent.success(), "send the signal");
    let status = child.wait().expect("wait for the program");
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).expect("read the rest");
    (status, rest)
}

/// One request answered proves the server's accept loop runs before the
/// signal is sent.
fn request_once(addr: &str) {
    let mut conn = TcpStream::connect(addr).expect("connect to the server");
    conn.write_all(b"GET / HTTP/1.0\r\nHost: test\r\n\r\n")
        .expect("send a request");
    let mut response = String::new();
    conn.read_to_string(&mut response)
        .expect("read the response");
    assert!(response.ends_with("hi"), "unexpected response: {response}");
}

#[test]
fn await_shutdown_returns_on_sigterm_and_sigint_on_every_tier() {
    let dir = scratch("waiter", WAITER);
    for signal in [libc::SIGTERM, libc::SIGINT] {
        for (tier, command) in [("vm", vm(&dir)), ("native", native(&dir))] {
            let (status, rest) = signal_after_first_line(command, signal, |line| {
                assert_eq!(line, "ready", "{tier}");
            });
            assert!(status.success(), "{tier} signal {signal}: {status:?}");
            assert_eq!(rest, "drained\n", "{tier} signal {signal}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn await_shutdown_beside_a_server_drains_on_sigterm_on_every_tier() {
    let dir = scratch("server", SERVER);
    for (tier, command) in [("vm", vm(&dir)), ("native", native(&dir))] {
        let (status, rest) = signal_after_first_line(command, libc::SIGTERM, request_once);
        assert!(status.success(), "{tier}: {status:?}");
        assert_eq!(rest, "drained\n", "{tier}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
