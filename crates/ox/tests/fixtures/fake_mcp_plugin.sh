#!/bin/sh
# Echo arguments and optional stdin config for standalone MCP auth tests.

set -eu

[ "$#" -gt 0 ] || exit 2
if [ "$1" = "--fail" ]; then
  exit 2
fi
printf 'args:%s\n' "$*"
if [ "$1" = "--config-stdin" ]; then
  printf 'stdin:'
  cat
  printf '\n'
fi
