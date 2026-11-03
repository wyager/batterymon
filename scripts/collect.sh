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
for page in "" devices gatt renogy victron; do
  curl -sS -m 10 "http://$IP/$page" > "$SNAP/${page:-summary}.txt" || echo "failed: /$page" >&2
done
echo "snapshot: $SNAP"

LOG=captures/events.log
# Lines are "seq t_ms text". A smaller seq than we have means the board rebooted.
pull_log() {
  local since=0
  [[ -s captures/.last_seq ]] && since=$(cat captures/.last_seq)
  while :; do
    local chunk
    chunk=$(curl -sS -m 10 "http://$IP/log?since=$since") || return 1
    [[ -z "$chunk" ]] && break
    local first
    first=$(head -1 <<<"$chunk" | cut -d' ' -f1)
    if (( first <= since )); then break; fi
    printf '%s\n' "$chunk" | sed "s/^/$(date +%s) /" >> "$LOG"
    since=$(tail -1 <<<"$chunk" | cut -d' ' -f1)
    echo "$since" > captures/.last_seq
  done
  # Board rebooted (seq restarted): reset and pull from the beginning next time.
  local last
  last=$(curl -sS -m 10 "http://$IP/" | awk '/^log_last_seq/ {print $2}')
  if [[ -n "$last" ]] && (( last < since )); then echo 0 > captures/.last_seq; fi
}
pull_log
echo "log: $LOG (last seq $(cat captures/.last_seq 2>/dev/null || echo 0))"
if [[ -n "$POLL" ]]; then
  while sleep "$POLL"; do pull_log || echo "poll failed $(date)" >&2; done
fi
