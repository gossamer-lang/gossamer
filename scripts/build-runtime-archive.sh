#!/usr/bin/env bash
# Builds the runtime archive compiled programs link, for one target triple,
# with the codegen flags the CLI build script gives the archives it builds
# (`build_runtime_into` in crates/gossamer-cli/build.rs). Release jobs use it
# for every archive the CLI build script does not produce for them, so a
# program links the same runtime whichever archive it gets.
#
# usage: scripts/build-runtime-archive.sh TRIPLE [build|zigbuild]
#
# The flags are added to any RUSTFLAGS already set (a target CPU, a static
# relocation model).
set -euo pipefail

triple="${1:?usage: $0 TRIPLE [build|zigbuild]}"
subcommand="${2:-build}"

flags="--cfg gos_program_archive"
case "$triple" in
    x86_64-*) flags="$flags -C llvm-args=-align-all-functions=6" ;;
esac
case "$triple" in
    *-linux-musl) flags="$flags -C relocation-model=static" ;;
esac

# Zig's baseline x86-64 CPU turns off 512-bit vectors (`evex512`), which
# libdeflate's AVX-512 code, chosen at run time, needs in its functions'
# target attributes. The flag allows them there; nothing else gets AVX-512.
if [ "$subcommand" = zigbuild ]; then
    case "$triple" in
        x86_64-*)
            cflags_var="CFLAGS_${triple//-/_}"
            export "$cflags_var=${!cflags_var:+${!cflags_var} }-mevex512"
            ;;
    esac
fi

# The archive is the only crate type asked for: with the crate's rlib in the
# same unit cargo leaves link-time optimization out.
case "$subcommand" in
    zigbuild) build=(cargo-zigbuild rustc) ;;
    *) build=(cargo rustc) ;;
esac

RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$flags" \
    "${build[@]}" --release --target "$triple" -p gossamer-runtime \
    --lib --crate-type staticlib
