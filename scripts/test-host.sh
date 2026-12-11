#!/usr/bin/env bash
# Run the unit tests of the modules that only use `core`, on the build
# machine. `cargo test` can't: the crate targets xtensa-esp32-none-elf and
# pulls in esp-hal. Each module is compiled on its own with the host's stable
# toolchain.
#
# Usage: scripts/test-host.sh
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=$(mktemp -d)
trap 'rm -rf "$OUT"' EXIT
for m in combustion json; do
  echo "== $m"
  rustup run stable rustc --edition 2024 --test -A dead_code \
    -o "$OUT/$m" "src/$m.rs"
  "$OUT/$m" --quiet
done
