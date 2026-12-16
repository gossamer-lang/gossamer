//! A reloadable `http::Server` gives up its `on_panic` hook when it stops, as
//! it gives up its handler, so serving a fresh server again and again keeps
//! nothing the old hooks captured.

#![allow(missing_docs)]

use std::process::Command;

const PROGRAM: &str = r#"
use std::{env, errors, http}

fn serve_once(hooked: bool) -> Result<(), errors::Error> {
    let names = (0..200).map(|i| f"page-{i}").collect::<Vec<String>>()
    let mut server = http::Server::new().reloadable(true)
    if hooked {
        let kept = names
        server = server.on_panic(|_r: http::Request, p: http::Panic| http::Response::text(500, f"{kept.len()} {p.message}"))
    }
    server.listen("127.0.0.1:0")?
    let addr = server.addr()
    let count = names.len()
    cohort {
        let serving = spawn(|| server.serve(|_r| Ok(http::Response::text(200, f"{count}"))))
        let _ = http::get(f"http://{addr}/", #[])?
        server.shutdown(1000)
        serving.join()??
    }
}

fn main() -> Result<(), errors::Error> {
    let args = env::args()
    for _ in 0..3 {
        serve_once(args[0] == "hook")?
    }
    Ok(())
}
"#;

#[test]
fn a_stopped_reloadable_server_releases_its_panic_hook() {
    let dir = std::env::temp_dir().join(format!("gos-hook-release-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let src = dir.join("hooks.gos");
    std::fs::write(&src, PROGRAM).expect("write program");
    let built = Command::new(env!("CARGO_BIN_EXE_gos"))
        .args(["build", "--release", "--out-dir"])
        .arg(&dir)
        .arg(&src)
        .output()
        .expect("spawn gos build");
    assert!(
        built.status.success(),
        "gos build --release failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    let ledger = |mode: &str| {
        let run = Command::new(dir.join("hooks"))
            .arg(mode)
            .env("GOS_LEAK_LEDGER", "1")
            .output()
            .expect("run release binary");
        assert!(run.status.success(), "{mode} run failed: {run:?}");
        String::from_utf8_lossy(&run.stderr)
            .lines()
            .find(|l| l.contains("LEAK LEDGER"))
            .unwrap_or_default()
            .to_string()
    };
    let plain = ledger("plain");
    let hooked = ledger("hook");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(hooked, plain, "a hooked server kept what its hook captured");
}
