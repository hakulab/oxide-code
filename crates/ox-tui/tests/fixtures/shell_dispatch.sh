#!/bin/sh
# Produce output distinct from the command typed into the prompt.

set -eu

[ "$#" -eq 0 ] || exit 2

printf 'shell-dispatch-ok'
