#!/bin/sh
set -eu

if [ "${1:-}" = "--socket" ]; then
  exit 1
fi

IFS= read -r _line
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"lines":["from-stdio"]}}'
