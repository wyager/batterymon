#!/usr/bin/env bash
# Build and upload firmware over Ethernet (no USB needed).
#
# Usage: scripts/ota.sh <board-ip>
#        FW=combustion scripts/ota.sh <board-ip>   (the Combustion firmware)
#
# Refuses if the board runs the other firmware variant (FORCE=1 overrides).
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

# Which firmware to build: FW=battery (default) or FW=combustion.
FW="${FW:-battery}"
case "$FW" in
  battery) FW_ARGS="" ;;
  combustion) FW_ARGS="--features combustion" ;;
  *) echo "FW must be battery or combustion (got '$FW')" >&2; exit 1 ;;
esac

# Don't put one board's firmware on the other. `GET /` names the running
# variant; images from before there were two don't, and are the battery one.
RUNNING=$(curl -sS -m 10 "http://$IP/" | awk '/^firmware / {print $2}') \
  || { echo "can't reach http://$IP/" >&2; exit 1; }
RUNNING="${RUNNING:-battery}"
if [[ "$RUNNING" != "$FW" && -z "${FORCE:-}" ]]; then
  echo "board at $IP runs the '$RUNNING' firmware, not '$FW'." >&2
  echo "Set FW=$RUNNING, or FORCE=1 to change what this board does." >&2
  exit 1
fi

# shellcheck disable=SC2086
cargo build --release $FW_ARGS ${CARGO_ARGS:-}
ELF=target/xtensa-esp32-none-elf/release/batterymon
IMG="target/ota-$FW.bin"
espflash save-image --chip esp32 "$ELF" "$IMG" >/dev/null
echo "image: $(wc -c < "$IMG") bytes"

# Read the token without echoing it; pass it via a header file, not argv.
HDR=$(mktemp)
trap 'rm -f "$HDR"' EXIT
printf 'Authorization: Bearer %s\n' "$(tr -d '\n' < "$TOKEN_FILE")" > "$HDR"
curl -sS --fail-with-body -m 300 -H @"$HDR" -T "$IMG" "http://$IP/ota"
echo "uploaded; board is rebooting. Check: curl http://$IP/ | head -3"
