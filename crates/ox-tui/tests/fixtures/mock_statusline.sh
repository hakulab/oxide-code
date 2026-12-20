#!/bin/sh
# Simulate a statusline plugin that supports only stdio.

set -eu

if [ "${1:-}" = "--socket" ]; then
  exit 1
fi
[ "$#" -eq 0 ] || exit 2

IFS= read -r line
id="${line#*\"id\":}"
id="${id%%[!0-9]*}"
printf '{"jsonrpc":"2.0","id":%s,"result":{"lines":["from-stdio"]}}\n' "$id"
