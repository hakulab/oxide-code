#!/bin/sh
# Usage: auth_counter.sh <counter_file> [--sleep <seconds>] [--expires-at <epoch>]

set -eu

counter_file=$1
shift

sleep_secs=
expires_at=

while [ $# -gt 0 ]; do
  case "$1" in
    --sleep)
      sleep_secs=$2
      shift 2
      ;;
    --expires-at)
      expires_at=$2
      shift 2
      ;;
    *)
      printf 'unexpected argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

if [ -n "$sleep_secs" ]; then
  sleep "$sleep_secs"
fi

count=0
if [ -f "$counter_file" ]; then
  count=$(cat "$counter_file")
fi
count=$((count + 1))
printf '%s\n' "$count" >"$counter_file"

if [ -n "$expires_at" ]; then
  printf '{"token":"tok-%s","headers":{"x-tenant":"tenant-1","x-override":"from-cred","x-attempt":"%s"},"expires_at":%s}\n' \
    "$count" "$count" "$expires_at"
else
  printf '{"token":"tok-%s","headers":{"x-tenant":"tenant-1","x-override":"from-cred","x-attempt":"%s"}}\n' \
    "$count" "$count"
fi
