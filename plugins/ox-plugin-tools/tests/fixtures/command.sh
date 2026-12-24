#!/bin/sh
# Exercise shell tool stream capture, exit status and process lifetime.

set -eu

[ "$#" -eq 1 ] || exit 2
case "$1" in
  large-stdout)
    awk 'BEGIN { for (i = 0; i < 80000; i++) printf "a" }'
    ;;
  large-stderr)
    awk 'BEGIN { for (i = 0; i < 80000; i++) printf "e" }' >&2
    printf 'TAIL_MARKER' >&2
    exit 1
    ;;
  permission-denied)
    printf 'denied\n' >&2
    awk 'BEGIN { for (i = 0; i < 80000; i++) printf "e" }' >&2
    exit 1
    ;;
  signal)
    printf 'before\n'
    kill -9 "$$"
    ;;
  close-stdout)
    printf 'hi\n'
    exec 1>&-
    exec sleep 10
    ;;
  stdout)
    printf 'hello\nworld\n'
    ;;
  mixed-failure)
    printf 'out line\n'
    printf 'err line\n' >&2
    exit 3
    ;;
  stderr-failure)
    printf 'failed\n' >&2
    exit 2
    ;;
  streams)
    printf 'line1\nline2\n'
    printf 'err1\n' >&2
    ;;
  session)
    printf '%s' "${OX_SESSION_ID-unset}"
    ;;
  *)
    printf 'unknown command mode: %s\n' "$1" >&2
    exit 2
    ;;
esac
