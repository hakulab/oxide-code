#!/bin/sh
# Emit large stdout payloads to verify bounded statusline command capture.

set -eu

mode="${1:-}"
case "$mode" in
  multiline)
    printf 'first-line\n'
    head -c 262144 /dev/zero \
      | tr '\0' 'x'
    ;;
  single-line)
    printf 'START-'
    head -c 65536 /dev/zero \
      | tr '\0' 'a'
    printf -- '-TAIL'
    ;;
  *)
    printf 'usage: %s <multiline|single-line>\n' "$0" >&2
    exit 2
    ;;
esac
