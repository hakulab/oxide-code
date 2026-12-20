#!/bin/sh
# Block a hook with a reason and optionally record that it ran.

set -eu

case "$#" in
  1) ;;
  3)
    [ "$2" = "--marker" ] || exit 2
    printf 'blocked\n' >"$3"
    ;;
  *) exit 2 ;;
esac
printf '%s\n' "$1" >&2
exit 2
