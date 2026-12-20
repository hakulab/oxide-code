#!/bin/sh
# Exercise local shell output capture on both streams and a nonzero exit.

set -eu

[ "$#" -eq 0 ] || exit 2

printf 'out'
printf 'err' >&2
exit 7
