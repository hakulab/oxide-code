#!/bin/sh
# Emit plugin diagnostics or the version supplied by the host.

set -eu

[ "$#" -eq 1 ] || exit 2
case "$1" in
  lines) printf 'boom line 1\nboom line 2\n' >&2 ;;
  crash)
    printf 'fatal startup detail 1\nfatal startup detail 2\n' >&2
    exit 2
    ;;
  version) printf '%s\n' "$OX_VERSION" >&2 ;;
  *) exit 2 ;;
esac
