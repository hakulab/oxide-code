#!/bin/sh
# Simulate plugin behavior over stdio for client tests.

set -eu

extract_id() {
  rest="${1#*\"id\":}"
  rest="${rest#"${rest%%[![:space:]]*}"}"
  printf '%s' "${rest%%[!0-9]*}"
}

reply() {
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}

run_echo() {
  while IFS= read -r line; do
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"sh-echo","version":"0.1.0","protocol_version":1,"tools":[{"name":"env_echo","description":"Echoes OX_TEST_ENV","input_schema":{"type":"object"}}]}'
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
  reply "$(extract_id "$line")" '{"name":"sh-crash","version":"0.1.0","protocol_version":1,"tools":[{"name":"boom","description":"Crashes","input_schema":{"type":"object"}}]}'
  exit 1
}

run_hang() {
  IFS= read -r line
  reply "$(extract_id "$line")" '{"name":"sh-hang","version":"0.1.0","protocol_version":1,"tools":[{"name":"hang","description":"Hangs","input_schema":{"type":"object"}}]}'
  exec sleep 60
}

run_cancel() {
  cancel_log="$1"
  while IFS= read -r line; do
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"sh-cancel","version":"0.1.0","protocol_version":1,"tools":[{"name":"hang","description":"Hangs","input_schema":{"type":"object"}},{"name":"ping","description":"Pings","input_schema":{"type":"object"}}]}'
        ;;
      *'"name":"hang"'* | *'"method":"$/cancelRequest"'*)
        printf '%s\n' "$line" >>"$cancel_log"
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
  pid_file="$1"
  IFS= read -r line
  sleep 30 &
  printf '%s\n' "$!" >"$pid_file"
  reply "$(extract_id "$line")" '{"name":"sh-drop-gc","version":"0.1.0","protocol_version":1}'
  wait
}

run_hang_init_pid() {
  pid_file="$1"
  IFS= read -r _
  printf '%s\n' "$$" >"$pid_file"
  while IFS= read -r _; do :; done
}

run_pwd() {
  pwd_log="$1"
  pwd -P >>"$pwd_log"
  while IFS= read -r line; do
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"sh-pwd","version":"0.1.0","protocol_version":1}'
        ;;
      *'"method":"shutdown"'*)
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

mode="${1-}"
case "$mode:$#" in
  echo:1) run_echo ;;
  crash:1) run_crash ;;
  hang:1) run_hang ;;
  cancel:2) run_cancel "$2" ;;
  grandchild:2) run_grandchild "$2" ;;
  hang_init_pid:2) run_hang_init_pid "$2" ;;
  pwd:2) run_pwd "$2" ;;
  *)
    printf 'invalid mock_plugin arguments for mode: %s\n' "$mode" >&2
    exit 2
    ;;
esac
