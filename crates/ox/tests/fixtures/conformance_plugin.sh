#!/usr/bin/env bash
# Simulate plugin responses for the CLI conformance checks.

set -euo pipefail

extract_id() {
  local rest
  rest="${1#*\"id\":}"
  rest="${rest#"${rest%%[![:space:]]*}"}"
  printf '%s' "${rest%%[!0-9]*}"
}

extract_method() {
  printf '%s' "$1" \
    | sed -n 's/.*"method":"\([^"]*\)".*/\1/p'
}

reply() {
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}

reply_error() {
  printf '{"jsonrpc":"2.0","id":%s,"error":{"code":%s,"message":"%s"}}\n' "$1" "$2" "$3"
}

run_conforming() {
  local line id method
  while IFS= read -r line; do
    id="$(extract_id "$line")"
    method="$(extract_method "$line")"
    case "$method" in
      initialize)
        reply "$id" '{"name":"demo","version":"1.0.0","protocol_version":1,"tools":[{"name":"echo","description":"Echo tool","input_schema":{"type":"object"}}],"commands":[{"name":"hello","description":"Say hello"}],"hooks":[{"event":"PreToolUse"}],"prompt_sections":[{"name":"intro","content":"hi"}],"attachment_converters":["application/pdf"],"compaction":true}'
        ;;
      tool/call)
        if [[ "$line" == *'"params":"not-an-object"'* ]]; then
          reply_error "$id" -32602 "invalid params"
        else
          reply_error "$id" -32601 "unknown tool"
        fi
        ;;
      command/list)
        reply "$id" '{"commands":[{"name":"hello","description":"Say hello"}]}'
        ;;
      command/invoke)
        reply_error "$id" -32601 "unknown command"
        ;;
      hook/invoke)
        reply "$id" '{}'
        ;;
      prompt/sections)
        reply "$id" '{"sections":[{"name":"intro","content":"hi"}]}'
        ;;
      attachment/convert)
        reply "$id" '{"blocks":[]}'
        ;;
      compaction/compact)
        reply "$id" '{"summary":"compacted summary"}'
        ;;
      shutdown)
        reply "$id" '{}'
        exit 0
        ;;
      '$/cancelRequest') ;;
      *)
        if [[ -n "$id" ]]; then
          reply_error "$id" -32601 "method not found"
        fi
        ;;
    esac
  done
}

run_non_conforming() {
  local line id method
  while IFS= read -r line; do
    id="$(extract_id "$line")"
    method="$(extract_method "$line")"
    case "$method" in
      initialize)
        reply "$id" '{"name":"minimal","version":"0.2.0","protocol_version":1}'
        ;;
      __ox_conformance/unknown_method)
        reply "$id" '{}'
        ;;
      shutdown)
        reply "$id" '{}'
        exit 0
        ;;
      '$/cancelRequest') ;;
      *)
        if [[ -n "$id" ]]; then
          reply_error "$id" -32601 "method not found"
        fi
        ;;
    esac
  done
}

run_bad_version() {
  local line
  while IFS= read -r line; do
    reply "$(extract_id "$line")" '{"name":"future","version":"2.0.0","protocol_version":99}'
  done
}

run_empty_name() {
  local line id method
  while IFS= read -r line; do
    id="$(extract_id "$line")"
    method="$(extract_method "$line")"
    case "$method" in
      initialize)
        reply "$id" '{"name":"","version":"1.0.0","protocol_version":1}'
        ;;
      shutdown)
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

[[ "$#" -eq 1 ]] || exit 2
mode="$1"
case "$mode" in
  conforming) run_conforming ;;
  non_conforming) run_non_conforming ;;
  bad_version) run_bad_version ;;
  empty_name) run_empty_name ;;
  *)
    printf 'unknown conformance_plugin mode: %s\n' "$mode" >&2
    exit 2
    ;;
esac
