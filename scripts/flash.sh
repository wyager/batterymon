#!/usr/bin/env bash
# Build, flash, and capture serial output for a bounded time, then exit.
# Non-interactive so it can be run by an agent without hanging on the monitor.
#
# Usage: scripts/flash.sh [seconds]        (default 15)
#        SKIP_FLASH=1 scripts/flash.sh 30  (just reset + capture logs)
#        CARGO_ARGS="--no-default-features" scripts/flash.sh
#        FW=combustion scripts/flash.sh    (the Combustion thermometer firmware)
set -euo pipefail
cd "$(dirname "$0")/.."
SECS="${1:-15}"
# shellcheck disable=SC1091
. "$HOME/export-esp.sh"

# Which firmware to build: FW=battery (default) or FW=combustion.
FW="${FW:-battery}"
case "$FW" in
  battery) FW_ARGS="" ;;
  combustion) FW_ARGS="--features combustion" ;;
  *) echo "FW must be battery or combustion (got '$FW')" >&2; exit 1 ;;
esac

# shellcheck disable=SC2086
cargo build --release $FW_ARGS ${CARGO_ARGS:-}
ELF=target/xtensa-esp32-none-elf/release/batterymon

if [[ -z "${SKIP_FLASH:-}" ]]; then
  # --erase-parts otadata: always boot the freshly flashed ota_0 image.
  espflash flash --chip esp32 --non-interactive \
    --partition-table partitions.csv --erase-parts otadata "$ELF"
fi

# macOS has no `timeout`; perl's alarm kills the monitor after $SECS.
# espflash monitor resets the chip first, so we see the boot from the start.
perl -e 'alarm shift; exec @ARGV' "$SECS" \
  espflash monitor --chip esp32 --non-interactive --elf "$ELF" || true
