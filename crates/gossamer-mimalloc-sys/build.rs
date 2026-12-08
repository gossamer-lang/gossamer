//! Compiles mimalloc's single-unit build, `src/c/src/static.c`, into a static
//! library.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.join("src").join("c");
    let static_source = root.join("src").join("static.c");
    println!("cargo:rerun-if-changed={}", root.display());
    println!("cargo:INCLUDE_DIR={}", root.join("include").display());

    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("CARGO_CFG_TARGET_OS");
    let target_family = env::var("CARGO_CFG_TARGET_FAMILY").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").expect("CARGO_CFG_TARGET_ARCH");
    let cargo_debug = env::var("DEBUG").is_ok_and(|value| value == "true" || value == "1");

    let mut build = cc::Build::new();
    build.include(root.join("include"));
    build.include(root.join("src"));

    if target_family != "windows" {
        build.flag_if_supported("-Wno-error=date-time");
    }

    if target_env == "msvc" {
        // mimalloc takes the C++ atomics path under MSVC and clang-cl.
        build.cpp(true);
        build.std("c++17");
        build.flag_if_supported("/Zc:__cplusplus");
        let wrapper = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("mimalloc.cc");
        write_wrapper(&wrapper, &static_source);
        build.file(wrapper);
    } else {
        build.file(&static_source);
    }

    // The runtime links this into shared libraries a host may `dlopen` after
    // it starts, where initial-exec TLS needs static TLS space glibc does not
    // reserve. Local-dynamic loads anywhere, and the linker relaxes it to
    // local-exec in an executable.
    if target_family == "unix" && target_os != "haiku" {
        build.flag_if_supported("-ftls-model=local-dynamic");
    }

    if env::var_os("CARGO_FEATURE_DEBUG").is_some() {
        build.define("MI_DEBUG", "3");
        build.define("MI_SHOW_ERRORS", "1");
    } else {
        build.define("MI_DEBUG", "0");
        if !cargo_debug {
            build.define("MI_BUILD_RELEASE", None);
            build.define("NDEBUG", None);
        }
    }

    build.compile("mimalloc");

    // 32-bit ARM Linux keeps its atomics in a separate library.
    if target_os == "linux" && target_arch == "arm" {
        let atomic = env::var("DEP_ATOMIC").unwrap_or_else(|_| "atomic".to_string());
        println!("cargo:rustc-link-lib={atomic}");
    }

    // The system libraries mimalloc's Windows layer calls.
    if target_os == "windows" {
        for lib in ["psapi", "shell32", "user32", "advapi32", "bcrypt"] {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}

/// Writes the C++ unit that includes `static.c`, as MSVC builds it.
fn write_wrapper(wrapper: &Path, static_source: &Path) {
    let include = static_source.to_string_lossy().replace('\\', "/");
    fs::write(wrapper, format!("#include \"{include}\"\n")).expect("write the C++ wrapper");
}
