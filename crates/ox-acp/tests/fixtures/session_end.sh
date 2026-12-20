#!/bin/sh
# Record each completed SessionEnd hook.

set -eu

[ "$#" -eq 1 ] || exit 2
printf 'ended\n' >>"$1"
