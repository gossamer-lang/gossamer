#!/usr/bin/env bash
# Unpacks a released `gos` archive as the installer lays it out and uses it:
# a program on every tier, and a project with a Rust binding, which compiles a
# proc-macro and loads the library it builds.
#
#   check-macos-package.sh ARCHIVE.zip
#
# Run from the repository root, with `cargo` and LLVM on PATH.
set -euo pipefail

archive="$1"
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT
export GOSSAMER_CACHE="$root/cache"

unzip -q "$archive" -d "$root/unpacked"
mkdir "$root/bin" "$root/lib"
cp "$root"/unpacked/*/gos "$root/bin/"
cp "$root"/unpacked/*/libgossamer_runtime*.a "$root/lib/"
gos="$root/bin/gos"
"$gos" --version

# The programs are copied out of the checkout, with the binding project and the
# crate it names at the same relative path.
work="$root/work"
mkdir -p "$work/feature-testing-examples" "$work/example-external-libraries" "$work/hello"
cp examples/hello_world.gos "$work/hello/"
cp -R feature-testing-examples/binding_all_tiers "$work/feature-testing-examples/"
cp -R example-external-libraries/tier_probe "$work/example-external-libraries/"

check() {
  local dir="$1" source="$2" name="$3" vm native release
  cd "$work/$dir"
  vm="$("$gos" run "$source")"
  native="$("$gos" run --native "$source")"
  "$gos" build --release "$source"
  release="$("./target/release/$name")"
  [ -n "$vm" ] || { echo "$name printed nothing"; exit 1; }
  [ "$vm" = "$native" ] || { echo "$name: --native differs from the VM"; exit 1; }
  [ "$vm" = "$release" ] || { echo "$name: the release binary differs from the VM"; exit 1; }
  echo "$name: ok on every tier"
}

check hello hello_world.gos hello_world
check feature-testing-examples/binding_all_tiers src/main.gos binding_all_tiers
