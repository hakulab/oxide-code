#!/bin/sh
# Usage: auth_counter.sh <counter_file> [--sleep <seconds>] [--expires-at <epoch>] [--bad-first-header]

set -eu

counter_file="$1"
shift

sleep_secs=
expires_at=
bad_first_header=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --sleep)
      sleep_secs="$2"
      shift 2
      ;;
    --expires-at)
      expires_at="$2"
      shift 2
      ;;
    --bad-first-header)
      bad_first_header=1
      shift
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

printf 'x\n' >>"$counter_file"
count="$(wc -l <"$counter_file" | tr -d '[:space:]')"

if [ "$bad_first_header" -eq 1 ] && [ "$count" -eq 1 ]; then
  printf '%s\n' '{"token":"tok-1","headers":{"X-Bad":"line1\r\nline2"}}'
elif [ -n "$expires_at" ]; then
  printf '{"token":"tok-%s","headers":{"x-tenant":"tenant-1","x-override":"from-cred","x-attempt":"%s"},"expires_at":%s}\n' \
    "$count" "$count" "$expires_at"
else
  printf '{"token":"tok-%s","headers":{"x-tenant":"tenant-1","x-override":"from-cred","x-attempt":"%s"}}\n' \
    "$count" "$count"
fi
