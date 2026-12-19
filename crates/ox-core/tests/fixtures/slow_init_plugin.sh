#!/bin/sh
# Minimal stdio JSON-RPC plugin that delays initialize and optionally hangs shutdown.

set -eu

while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      sleep 0.25
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocol_version":1,"name":"slow-init","version":"0.1.0"}}\n'
      ;;
    *'"method":"shutdown"'*)
      if [ "${HANG_SHUTDOWN:-0}" = "1" ]; then
        sleep 5
      else
        printf '{"jsonrpc":"2.0","id":2,"result":{}}\n'
        exit 0
      fi
      ;;
  esac
done
