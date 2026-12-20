#!/bin/sh
# Record the PIDs of long-lived children for process group tests.

set -eu

cleanup() {
  for pid in $children; do
    kill -KILL "$pid" 2>/dev/null || :
  done
}

[ "$#" -gt 0 ] || exit 2
children=''
trap cleanup EXIT
while [ "$#" -gt 0 ]; do
  if [ "$1" = --trapped ]; then
    shift
    # The child must inherit ignored SIGTERM before the test sees its PID.
    trap '' TERM
  fi
  case "${1:-}" in
    '' | -*) exit 2 ;;
  esac
  sleep 30 &
  trap - TERM
  children="$children $!"
  printf '%s\n' "$!" >"$1"
  shift
done
trap - EXIT
wait
