#!/bin/sh
# Simulate an editor saving a prompt with different line endings.

set -eu

[ "$#" -eq 2 ] || exit 2
case "$1" in
  lf)
    content="$(cat "$2")"
    printf '%s updated\n' "$content" >"$2"
    ;;
  crlf)
    printf 'hello\r\n' >"$2"
    ;;
  *) exit 2 ;;
esac
