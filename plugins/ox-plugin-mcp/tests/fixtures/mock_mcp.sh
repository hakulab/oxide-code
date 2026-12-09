#!/bin/sh
set -eu

mode=$1

extract_id() {
  printf '%s' "$1" | sed -n 's/.*"id":\([0-9]*\).*/\1/p'
}

reply() {
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}

run_noisy() {
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        printf '\n'
        printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/progress","params":{}}'
        reply "$id" '{"protocolVersion":"2024-11-05","capabilities":{}}'
        ;;
    esac
  done
}

run_empty() {
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"protocolVersion":"2024-11-05","capabilities":{}}'
        ;;
      *'"method":"tools/list"'*)
        reply "$id" '{"tools":[]}'
        ;;
    esac
  done
}

run_prompts() {
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"protocolVersion":"2024-11-05","capabilities":{"prompts":{}}}'
        ;;
      *'"method":"tools/list"'*)
        reply "$id" '{"tools":[]}'
        ;;
      *'"method":"prompts/list"'*)
        reply "$id" '{"prompts":[{"name":"review","description":"Review PR","arguments":[{"name":"pr","description":"PR number","required":true}]}]}'
        ;;
      *'"method":"prompts/get"'*)
        reply "$id" '{"description":"Review PR","messages":[{"role":"user","content":{"type":"text","text":"Please review PR #42"}}]}'
        ;;
    esac
  done
}

run_echo() {
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock-stdio","version":"0.1.0"}}'
        ;;
      *'"method":"tools/list"'*)
        reply "$id" '{"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}]}'
        ;;
      *'"method":"tools/call"'*)
        reply "$id" '{"content":[{"type":"text","text":"stdio-ok"}],"isError":false}'
        ;;
    esac
  done
}

case "$mode" in
  noisy) run_noisy ;;
  empty) run_empty ;;
  prompts) run_prompts ;;
  echo) run_echo ;;
  *)
    printf 'unknown mock_mcp mode: %s\n' "$mode" >&2
    exit 1
    ;;
esac
