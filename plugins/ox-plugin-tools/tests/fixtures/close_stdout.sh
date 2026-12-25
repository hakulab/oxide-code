#!/bin/sh
# Keep the task running after its stdout reader reaches EOF.

set -eu

printf 'early\n'
exec >&-
printf 'ready\n' >&2
exec sleep 30
