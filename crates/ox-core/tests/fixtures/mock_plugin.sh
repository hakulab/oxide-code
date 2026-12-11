#!/bin/sh
# Usage: mock_plugin.sh <echo|crash|hang|cancel|grandchild>

set -eu

mode=$1

extract_id() {
  id_key='"id":'
  case "$1" in
    *"$id_key"*)
      rest=${1#*"$id_key"}
      rest=${rest#"${rest%%[![:space:]]*}"}
      printf '%s' "${rest%%[!0-9]*}"
      ;;
  esac
}

reply() {
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}

run_echo() {
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"sh-echo","version":"0.1.0","tools":[{"name":"env_echo","description":"Echoes OX_TEST_ENV","input_schema":{"type":"object"}}]}'
        ;;
      *'"method":"tool/call"'*)
        reply "$id" "$(printf '{"content":"env=%s","is_error":false}' "$OX_TEST_ENV")"
        ;;
      *'"method":"shutdown"'*)
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

run_crash() {
  IFS= read -r line
  reply "$(extract_id "$line")" '{"name":"sh-crash","version":"0.1.0","tools":[{"name":"boom","description":"Crashes","input_schema":{"type":"object"}}]}'
  exit 1
}

run_hang() {
  IFS= read -r line
  reply "$(extract_id "$line")" '{"name":"sh-hang","version":"0.1.0","tools":[{"name":"hang","description":"Hangs","input_schema":{"type":"object"}}]}'
  exec sleep 60
}

run_cancel() {
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"sh-cancel","version":"0.1.0","tools":[{"name":"hang","description":"Hangs","input_schema":{"type":"object"}},{"name":"ping","description":"Pings","input_schema":{"type":"object"}}]}'
        ;;
      *'"method":"$/cancelRequest"'*)
        printf '%s\n' "$line" >>"$OX_CANCEL_LOG"
        ;;
      *'"name":"ping"'*)
        reply "$id" '{"content":"pong-after-timeout","is_error":false}'
        ;;
      *'"method":"shutdown"'*)
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

run_grandchild() {
  IFS= read -r line
  sleep 30 &
  printf '%s\n' "$!" >"$OX_PID_FILE"
  reply "$(extract_id "$line")" '{"name":"sh-drop-gc","version":"0.1.0"}'
  wait
}

case "$mode" in
  echo) run_echo ;;
  crash) run_crash ;;
  hang) run_hang ;;
  cancel) run_cancel ;;
  grandchild) run_grandchild ;;
  *)
    printf 'unknown mock_plugin mode: %s\n' "$mode" >&2
    exit 1
    ;;
esac
