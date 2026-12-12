//! `gos` - command-line entry point for the Gossamer toolchain.
//!
//! The actual subcommand surface lives in [`gossamer_cli::cli`], its clap
//! derive and dispatch table. This shim installs the project's
//! `[rust-bindings]` first, for the subcommands that compile or run it, so
//! the resolver, the VM, and the JIT see their items.

#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    export_own_path();
    gossamer_cli::prepare_main_thread();
    gossamer_codegen_llvm::set_host_probe(gossamer_codegen_llvm::HostProbe {
        available_memory: gossamer_runtime::memory_limit::available_memory,
        physical_cores: gossamer_runtime::platform::physical_cores,
    });
    // Every subcommand runs on one growable stack, so the compiler and the
    // program it runs share the pages either touches.
    gossamer_coro::on_growable_stack(gossamer_coro::stack_limit_bytes(), || {
        let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        if let Err(err) = gossamer_cli::install_bindings_for_args(&args) {
            eprintln!("error: {err:#}");
            return ExitCode::FAILURE;
        }
        gossamer_cli::run_main_with_args(&args)
    })
}

/// Sets `GOS` to this executable for the program it runs and every process
/// it starts, as Cargo sets `CARGO`, so a program or test that runs the
/// toolchain runs this one rather than whichever `gos` is first on the path.
/// A path that is not UTF-8 leaves `GOS` unset.
fn export_own_path() {
    if let Some(exe) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.to_str().map(str::to_string))
    {
        gossamer_runtime::safe_env::set_env("GOS", &exe);
    }
}
