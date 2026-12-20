#!/bin/sh
# Record each stop attempt and block the first one.

set -eu

[ "$#" -eq 1 ] || exit 2
payload="$(cat)"
printf '%s\n' "$payload" >>"$1"
case "$payload" in
  *'"stop_block_count":0'*)
    printf 'run cargo test before stopping\n' >&2
    exit 2
    ;;
esac
