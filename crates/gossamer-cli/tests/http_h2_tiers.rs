//! `http::serve_h2c` answers the same on the VM and in a release build: a
//! handler's response headers reach the client, and a handler that panics
//! gets the plain 500 the HTTP/1.1 server sends.

#![allow(missing_docs)]

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;

const PROGRAM: &str = r#"
use std::{env, http}

struct App {
    fn serve(&self, r: http::Request) -> Result<http::Response, http::Error> {
        if r.path == "/boom" {
            panic("handler failed")
        }
        Ok(http::Response::text(200, "fine").with_header("x-tier", "same"))
    }
}

fn main() {
    let args = env::args()
    let port = args[args.len() - 1]
    if let Err(e) = http::serve_h2c(f"127.0.0.1:{port}", App {}) {
        eprintln(f"serve failed: {e}")
    }
}
"#;

/// A loopback port no listener holds once this answers.
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("local_addr").port()
}

/// Kills the server when the test ends, however it ends.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts `command` with `port` as its last argument and waits until it
/// accepts connections; binding is asynchronous, so readiness is observable
/// only by connecting.
fn start(mut command: Command, port: u16) -> Server {
    let child = command
        .arg(port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    let server = Server(child);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let started = Instant::now();
    while TcpStream::connect(addr).is_err() {
        assert!(
            started.elapsed() < Duration::from_mins(1),
            "server never listened"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    server
}

/// Status, the `x-tier` and `content-type` headers, and body of a GET of `path`.
fn get(port: u16, path: &str) -> (u16, Option<String>, Option<String>, String) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio rt");
    let uri = format!("http://127.0.0.1:{port}{path}");
    rt.block_on(async move {
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let (mut client, conn) = h2::client::handshake(tcp).await.expect("handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let request = http::Request::get(uri).body(()).expect("request");
        let (response, _) = client.send_request(request, true).expect("send");
        let response = tokio::time::timeout(Duration::from_secs(30), response)
            .await
            .expect("response deadline")
            .expect("response");
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .map(|v| v.to_str().unwrap_or_default().to_string())
        };
        let status = response.status().as_u16();
        let (tier, content_type) = (header("x-tier"), header("content-type"));
        let mut body = response.into_body();
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk: Bytes = chunk.expect("body chunk");
            let _ = body.flow_control().release_capacity(chunk.len());
            bytes.extend_from_slice(&chunk);
        }
        (
            status,
            tier,
            content_type,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    })
}

fn transcript(command: Command) -> Vec<(u16, Option<String>, Option<String>, String)> {
    let port = free_port();
    let _server = start(command, port);
    vec![get(port, "/ok"), get(port, "/boom")]
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gos-h2-tiers-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn write_program(dir: &Path) -> PathBuf {
    let src = dir.join("h2_tiers.gos");
    std::fs::write(&src, PROGRAM).expect("write program");
    src
}

#[test]
fn h2c_headers_and_panics_answer_the_same_on_every_tier() {
    let vm_dir = scratch("vm");
    let vm_src = write_program(&vm_dir);
    let mut vm = Command::new(env!("CARGO_BIN_EXE_gos"));
    vm.arg("run").arg(&vm_src).arg("--");
    let vm_answers = transcript(vm);

    let native_dir = scratch("native");
    let native_src = write_program(&native_dir);
    let built = Command::new(env!("CARGO_BIN_EXE_gos"))
        .args(["build", "--release", "--out-dir"])
        .arg(&native_dir)
        .arg(&native_src)
        .output()
        .expect("spawn gos build");
    assert!(
        built.status.success(),
        "gos build --release failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    let native_answers = transcript(Command::new(native_dir.join("h2_tiers")));

    let _ = std::fs::remove_dir_all(&vm_dir);
    let _ = std::fs::remove_dir_all(&native_dir);
    assert_eq!(vm_answers[0].0, 200);
    assert_eq!(vm_answers[0].1.as_deref(), Some("same"));
    assert_eq!(vm_answers[0].3, "fine");
    assert_eq!(vm_answers[1].0, 500);
    assert_eq!(vm_answers[1].3, "internal server error");
    assert_eq!(native_answers, vm_answers);
}
