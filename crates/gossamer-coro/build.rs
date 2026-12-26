//! Emits `cfg(asan)` under `AddressSanitizer` and `cfg(tsan)` under
//! `ThreadSanitizer`, read from the rustflags the sanitizer jobs set, since
//! `cfg(sanitize)` is nightly-only.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(asan)");
    println!("cargo:rustc-check-cfg=cfg(tsan)");
    println!("cargo:rerun-if-env-changed=RUSTFLAGS");
    println!("cargo:rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
    let flags = std::env::var("CARGO_ENCODED_RUSTFLAGS")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("RUSTFLAGS").ok())
        .unwrap_or_default();
    if flags.contains("sanitizer=address") {
        println!("cargo:rustc-cfg=asan");
    }
    if flags.contains("sanitizer=thread") {
        println!("cargo:rustc-cfg=tsan");
    }
}
