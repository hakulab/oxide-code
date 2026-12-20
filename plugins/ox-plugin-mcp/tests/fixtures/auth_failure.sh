#!/bin/sh
# Simulate a failed auth command that printed sensitive stdout.

set -eu

[ "$#" -eq 0 ] || exit 2
printf 'leaked-stdout-secret'
printf 'auth denied' >&2
exit 2
