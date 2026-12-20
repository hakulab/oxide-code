#!/bin/sh
# Produce nonempty output that the statusline must discard on failure.

set -eu

[ "$#" -eq 0 ] || exit 2
printf 'unusable\n'
exit 1
