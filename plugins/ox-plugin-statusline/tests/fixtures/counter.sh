#!/bin/sh
# Count statusline command invocations across processes.

set -eu

[ "$#" -ge 2 ] || exit 2
counter_file="$1"
prefix="$2"
shift 2

sleep_secs=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --sleep)
      [ "$#" -ge 2 ] || exit 2
      sleep_secs="$2"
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

printf 'x\n' >>"$counter_file"
count=0
while IFS= read -r _; do
  count=$((count + 1))
done <"$counter_file"
printf '%s-%d\n' "$prefix" "$count"
