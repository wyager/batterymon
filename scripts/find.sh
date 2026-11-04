#!/usr/bin/env bash
# Find the board on a subnet by probing each address's HTTP status page for
# the "build " and "boot " lines only this firmware prints. Prints matching IPs.
#
# Usage: scripts/find.sh [prefix] [first] [last]
# Defaults to the automation VLAN's DHCP pool, 10.20.7.100-200 (see the sdn project).
set -euo pipefail
PREFIX="${1:-10.20.7}"
FIRST="${2:-100}"
LAST="${3:-200}"
probe() {
  local body
  body=$(curl -s -m 3 "http://$1/" 2>/dev/null) || return 0
  if grep -q '^build ' <<<"$body" && grep -q '^boot ' <<<"$body"; then
    echo "$1  $(grep -m1 '^build ' <<<"$body")"
  fi
}
for i in $(seq "$FIRST" "$LAST"); do probe "$PREFIX.$i" & done
wait
