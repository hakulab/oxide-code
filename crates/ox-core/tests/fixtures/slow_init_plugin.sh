#!/bin/sh
# Delay plugin initialization and optionally stall shutdown.

set -eu

extract_id() {
  rest="${1#*\"id\":}"
  rest="${rest#"${rest%%[![:space:]]*}"}"
  printf '%s' "${rest%%[!0-9]*}"
}

hang_shutdown=false
while [ "$#" -gt 0 ]; do
  case "$1" in
    --hang-shutdown)
      hang_shutdown=true
      shift
      ;;
    *)
      printf 'unexpected argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

while IFS= read -r line; do
  id="$(extract_id "$line")"
  case "$line" in
    *'"method":"initialize"'*)
      sleep 0.25
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocol_version":1,"name":"slow-init","version":"0.1.0"}}\n' \
        "$id"
      ;;
    *'"method":"shutdown"'*)
      if [ "$hang_shutdown" = true ]; then
        sleep 5
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
        exit 0
      fi
      ;;
  esac
done
