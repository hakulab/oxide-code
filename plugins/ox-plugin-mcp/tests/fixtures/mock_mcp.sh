#!/bin/sh
# Simulate an MCP server over stdio.

set -eu

extract_id() {
  printf '%s' "$1" \
    | sed -n 's/.*"id":\([0-9]*\).*/\1/p'
}

reply() {
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}

handle_noisy() {
  case "$2" in
    *'"method":"initialize"'*)
      printf '\n'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
      reply "$1" '{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"mock-stdio","version":"0.1.0"}}'
      ;;
  esac
}

handle_empty() {
  case "$2" in
    *'"method":"initialize"'*)
      reply "$1" '{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"mock-stdio","version":"0.1.0"}}'
      ;;
    *'"method":"tools/list"'*)
      reply "$1" '{"tools":[]}'
      ;;
  esac
}

handle_prompts() {
  case "$2" in
    *'"method":"initialize"'*)
      reply "$1" '{"protocolVersion":"2024-11-05","capabilities":{"prompts":{}},"serverInfo":{"name":"mock-stdio","version":"0.1.0"}}'
      ;;
    *'"method":"tools/list"'*)
      reply "$1" '{"tools":[]}'
      ;;
    *'"method":"prompts/list"'*)
      reply "$1" '{"prompts":[{"name":"review","description":"Review PR","arguments":[{"name":"pr","description":"PR number","required":true}]}]}'
      ;;
    *'"method":"prompts/get"'*)
      reply "$1" '{"description":"Review PR","messages":[{"role":"user","content":{"type":"text","text":"Please review PR #42"}}]}'
      ;;
  esac
}

handle_echo() {
  case "$2" in
    *'"method":"initialize"'*)
      reply "$1" '{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock-stdio","version":"0.1.0"}}'
      ;;
    *'"method":"tools/list"'*)
      reply "$1" '{"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}]}'
      ;;
    *'"method":"tools/call"'*)
      reply "$1" '{"content":[{"type":"text","text":"stdio-ok"}],"isError":false}'
      ;;
  esac
}

[ "$#" -eq 1 ] || exit 2
mode="$1"
case "$mode" in
  noisy | empty | prompts | echo) ;;
  startup-failure)
    printf '%s\n' 'starting chrome-devtools-mcp' "Error: No such option '--executable-path'" >&2
    exit 2
    ;;
  *)
    printf 'unknown mock_mcp mode: %s\n' "$mode" >&2
    exit 2
    ;;
esac

while IFS= read -r line; do
  id="$(extract_id "$line")"
  "handle_$mode" "$id" "$line"
done
