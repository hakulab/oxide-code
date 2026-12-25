#!/bin/sh
# Exercise process output capture with echo, closed stdin, or large stdout / stderr streams.

set -eu

[ "$#" -eq 1 ] || exit 2
case "$1" in
  echo)
    cat
    printf 'err-msg' >&2
    ;;
  close_stdin)
    exec <&-
    printf 'done'
    ;;
  large_stdout)
    head -c 262144 /dev/zero \
      | tr '\0' 'x'
    head -c 16 /dev/zero \
      | tr '\0' 'e' >&2
    ;;
  *)
    printf 'unknown process_io mode: %s\n' "$1" >&2
    exit 2
    ;;
esac
