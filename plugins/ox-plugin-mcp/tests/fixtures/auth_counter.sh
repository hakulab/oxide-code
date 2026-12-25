#!/bin/sh
# Increment a counter file at $1 and emit `tok-<count>` for auth_command tests.

set -eu

[ "$#" -eq 1 ] || exit 2
counter_file="$1"
count=0
if [ -f "$counter_file" ]; then
  count="$(cat "$counter_file")"
fi
count=$((count + 1))
printf '%s\n' "$count" > "$counter_file"
printf 'tok-%s\n' "$count"
