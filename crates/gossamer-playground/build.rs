//! Gives the browser build room on its stack for the interpreter's nested
//! calls.
//!
//! A wasm module's stack is a fixed part of its memory, 1 MiB unless the
//! linker is told otherwise. A call the interpreter makes from native code
//! nests on it, a few kilobytes at a time, up to the nesting limit the
//! interpreter keeps in a browser.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        println!("cargo:rustc-link-arg=-zstack-size={}", 16 * 1024 * 1024);
    }
}
