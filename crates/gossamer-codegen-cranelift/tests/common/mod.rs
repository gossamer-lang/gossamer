use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

pub(crate) fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

/// The `gos` these tests drive: the harness's `CARGO_BIN_EXE_gos` when set,
/// else the one in this test's own target profile, built on first use.
pub(crate) fn gos_bin() -> PathBuf {
    static GOS: OnceLock<PathBuf> = OnceLock::new();
    GOS.get_or_init(|| {
        if let Ok(path) = std::env::var("CARGO_BIN_EXE_gos") {
            return PathBuf::from(path);
        }
        // The test executable sits at `<target>/<profile>/deps/<name>`, so its
        // ancestors name the target directory cargo is building into, which
        // is where the `cargo build` below places the binary too.
        let target = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.parent()?.parent()?.to_path_buf()))
            .unwrap_or_else(|| workspace_root().join("target"));
        let mut path = target.join("debug").join("gos");
        if !std::env::consts::EXE_EXTENSION.is_empty() {
            path.set_extension(std::env::consts::EXE_EXTENSION);
        }
        if !path.exists() {
            let mut cmd = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
            cmd.args(["build", "--quiet", "--bin", "gos"])
                .current_dir(workspace_root());
            // A build takes as long as the workspace needs; the job's own
            // limit bounds it.
            let out = cmd.output().expect("spawn cargo build --bin gos");
            assert!(
                out.status.success(),
                "building gos failed:\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        path
    })
    .clone()
}
