#!/usr/bin/env bash
# Builds the runtime archive programs link for TRIPLE, laid out and inlined by
# how often its code ran in train.gos, and writes it to OUTPUT.
#
# The profile is recorded here rather than kept in the repository: a symbol's
# name holds a hash of the crate's version, so a profile fits the sources it
# was recorded from. Functions the program never reached keep the build they
# have without a profile (`-sparse` leaves them out of it).
#
# usage: scripts/runtime-profile/record.sh TRIPLE OUTPUT [GOS]
#
# TRIPLE has to be one this machine runs programs of. GOS is the toolchain that
# builds train.gos, target/release/gos unless given. Needs the `llvm-tools`
# component of the Rust toolchain.
set -euo pipefail

usage="usage: $0 TRIPLE OUTPUT [GOS]"
triple="${1:?$usage}"
output="$(realpath -m "${2:?$usage}")"
root="$(cd "$(dirname "$0")/../.." && pwd)"
gos="$(realpath "${3:-$root/target/release/gos}")"
cd "$root"

work="$(realpath -m "${CARGO_TARGET_DIR:-target}")/runtime-profile/$triple"
host="$(rustc -vV | sed -n 's/^host: //p')"
profdata="$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata"
[ -x "$profdata" ] || {
    echo "no $profdata: run 'rustup component add llvm-tools'" >&2
    exit 1
}
mkdir -p "$work/program"
rm -f "$work"/*.profraw

# Both builds share one directory, so cargo gives their symbols one hash.
archive() {
    CARGO_TARGET_DIR="$work/cargo" RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$1" \
        scripts/build-runtime-archive.sh "$triple"
}
built="$work/cargo/$triple/release/libgossamer_runtime.a"

archive "-C profile-generate=$work"
cp "$built" "$work/counting.a"
cp scripts/runtime-profile/train.gos "$work/program/train.gos"
# A program with C declarations of its own, as train.gos is, links the host's C
# library unless it names another target.
archive_var="GOS_RUNTIME_LIB"
link=(--dynamic)
case "$triple" in
    *-linux-musl)
        archive_var="GOS_RUNTIME_LIB_$(echo "$triple" | tr 'a-z.-' 'A-Z__')"
        link=(--target "$triple")
        ;;
esac
(
    cd "$work/program"
    env -u RUSTFLAGS "$archive_var=$work/counting.a" "$gos" build --release "${link[@]}" train.gos
    LLVM_PROFILE_FILE="$work/train.profraw" ./target/release/train
)
"$profdata" merge -sparse -o "$work/train.profdata" "$work/train.profraw"

# Promoting an indirect call makes it name its usual target, so a scheduler
# that often ran the HTTP server's task would bring the server into every
# program.
archive "-C profile-use=$work/train.profdata -C llvm-args=-disable-icp"
mkdir -p "$(dirname "$output")"
cp "$built" "$output"
