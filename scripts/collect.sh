#!/usr/bin/env bash
# Pull everything the board has captured into captures/<timestamp>/, and
# append new event-log lines to captures/events.log (resumes from the last seq).
#
# Usage: scripts/collect.sh <board-ip>            one snapshot
#        scripts/collect.sh <board-ip> <seconds>  keep polling the log
set -euo pipefail
cd "$(dirname "$0")/.."
IP="${1:?usage: scripts/collect.sh <board-ip> [poll-seconds]}"
POLL="${2:-}"
mkdir -p captures
SNAP="captures/$(date +%Y%m%d-%H%M%S)"
mkdir -p "$SNAP"
# The board says which firmware it runs (older battery images don't).
if curl -sS -m 10 "http://$IP/" | grep -q '^firmware combustion'; then
  PAGES=(devices combustion status.json)
else
  PAGES=(devices gatt renogy victron)
fi
for page in "" "${PAGES[@]}"; do
  curl -sS -m 10 "http://$IP/$page" > "$SNAP/${page:-summary}.txt" || echo "failed: /$page" >&2
done
echo "snapshot: $SNAP"

LOG=captures/events.log
# Lines are "seq t_ms text". captures/.last_seq holds "<boot_epoch> <seq>";
# boot_epoch (now - uptime) changes when the board reboots, and seq restarts.
boot_epoch() {
  local up
  up=$(curl -sS -m 10 "http://$IP/" | awk '/^uptime_s/ {print $2}') || return 1
  [[ -n "$up" ]] || return 1
  echo $(( $(date +%s) - up ))
}
pull_log() {
  local boot since=0 saved_boot=0 saved_seq=0
  boot=$(boot_epoch) || return 1
  [[ -s captures/.last_seq ]] && read -r saved_boot saved_seq < captures/.last_seq
  # Same boot if the epochs agree to within a minute (uptime/clock jitter).
  if (( saved_boot > 0 && boot - saved_boot < 60 && saved_boot - boot < 60 )); then
    since=$saved_seq; boot=$saved_boot
  else
    echo "board rebooted since last pull; reading its log from the start" >&2
  fi
  while :; do
    local chunk
    chunk=$(curl -sS -m 10 "http://$IP/log?since=$since") || return 1
    [[ -z "$chunk" ]] && break
    local first
    first=$(head -1 <<<"$chunk" | cut -d' ' -f1)
    if (( first <= since )); then break; fi
    printf '%s\n' "$chunk" | sed "s/^/$boot /" >> "$LOG"
    since=$(tail -1 <<<"$chunk" | cut -d' ' -f1)
  done
  echo "$boot $since" > captures/.last_seq
}
pull_log
echo "log: $LOG (boot/seq $(cat captures/.last_seq 2>/dev/null || echo none))"
if [[ -n "$POLL" ]]; then
  while sleep "$POLL"; do pull_log || echo "poll failed $(date)" >&2; done
fi
