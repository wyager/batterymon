#!/usr/bin/env bash
# Build and upload firmware over Ethernet (no USB needed).
#
# Usage: scripts/ota.sh <board-ip>
#
# The board writes the image to its inactive slot and reboots into it. If the
# new image doesn't stay up with the network for ~60 s within 3 boots, the
# board rolls back to the previous image on its own.
set -euo pipefail
cd "$(dirname "$0")/.."
IP="${1:?usage: scripts/ota.sh <board-ip>}"
TOKEN_FILE=keys/ota.token
[[ -f "$TOKEN_FILE" ]] || { echo "missing $TOKEN_FILE" >&2; exit 1; }
# shellcheck disable=SC1091
. "$HOME/export-esp.sh"

# shellcheck disable=SC2086
cargo build --release ${CARGO_ARGS:-}
ELF=target/xtensa-esp32-none-elf/release/batterymon
IMG=target/ota.bin
espflash save-image --chip esp32 "$ELF" "$IMG" >/dev/null
echo "image: $(wc -c < "$IMG") bytes"

# Read the token without echoing it; pass it via a header file, not argv.
HDR=$(mktemp)
trap 'rm -f "$HDR"' EXIT
printf 'Authorization: Bearer %s\n' "$(tr -d '\n' < "$TOKEN_FILE")" > "$HDR"
curl -sS --fail-with-body -m 300 -H @"$HDR" -T "$IMG" "http://$IP/ota"
echo "uploaded; board is rebooting. Check: curl http://$IP/ | head -3"
