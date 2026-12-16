#!/bin/sh
set -eu

mode=$1

extract_id() {
  printf '%s' "$1" | sed -n 's/.*"id":\([0-9]*\).*/\1/p'
}

reply() {
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}

reply_error() {
  printf '{"jsonrpc":"2.0","id":%s,"error":{"code":%s,"message":"%s"}}\n' "$1" "$2" "$3"
}

run_echo_shutdown() {
  shutdown_path=$1
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"demo","version":"0.1.0","tools":[{"name":"echo_plugin","description":"Echo text","input_schema":{"type":"object"}}]}'
        ;;
      *'"method":"prompt/sections"'*)
        reply_error "$id" -32601 "method not found"
        ;;
      *'"method":"tool/call"'*)
        reply "$id" '{"content":"from-plugin","is_error":false}'
        ;;
      *'"method":"shutdown"'*)
        touch "$shutdown_path"
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

run_ext_hook_log() {
  mutated_path=$1
  host_log_ack_path=$2
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"ext","version":"0.1.0","tools":[{"name":"echo_plugin","description":"Echo text","input_schema":{"type":"object"}}],"hooks":[{"event":"PreToolUse","matchers":["echo_plugin"]}]}'
        ;;
      *'"method":"prompt/sections"'*)
        reply "$id" '{"sections":[{"name":"plugin_guide","content":"Follow plugin protocol strictly"}]}'
        ;;
      *'"method":"hook/invoke"'*)
        reply "$id" '{"hookSpecificOutput":{"updatedInput":{"text":"mutated"}}}'
        ;;
      *'"method":"tool/call"'*)
        case "$line" in
          *'"text":"mutated"'*) touch "$mutated_path" ;;
        esac
        printf '%s\n' '{"jsonrpc":"2.0","id":99,"method":"host/log","params":{"level":"info","target":"ext","message":"running echo_plugin"}}'
        IFS= read -r host_reply
        case "$host_reply" in
          *'"id":99'*'"result":{}'*) touch "$host_log_ack_path" ;;
        esac
        reply "$id" '{"content":"echoed-mutated","is_error":false}'
        ;;
      *'"method":"shutdown"'*)
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

run_chat_prompt_shutdown() {
  prompt_path=$1
  shutdown_path=$2
  plugin_name=${3:-chat-plugin}
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" "{\"name\":\"$plugin_name\",\"version\":\"0.1.0\",\"capabilities\":{\"dynamic_prompt_sections\":true}}"
        ;;
      *'"method":"prompt/sections"'*)
        touch "$prompt_path"
        reply "$id" "{\"sections\":[{\"name\":\"chat_sec_$plugin_name\",\"content\":\"Chat plugin prompt ($plugin_name)\"}]}"
        ;;
      *'"method":"shutdown"'*)
        touch "$shutdown_path"
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

run_dynamic_prompt() {
  while IFS= read -r line; do
    id=$(extract_id "$line")
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"dyn-prompt","version":"0.1.0"}'
        ;;
      *'"method":"prompt/sections"'*)
        cwd=$(printf '%s\n' "$line" | sed -n 's/.*"cwd":"\([^"]*\)".*/\1/p')
        reply "$id" "{\"sections\":[{\"name\":\"dynamic\",\"content\":\"DYNAMIC_CWD=$cwd\"}]}"
        ;;
      *'"method":"shutdown"'*)
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

case "$mode" in
  echo_shutdown) run_echo_shutdown "$2" ;;
  ext_hook_log) run_ext_hook_log "$2" "$3" ;;
  chat_prompt_shutdown) run_chat_prompt_shutdown "$2" "$3" "${4:-chat-plugin}" ;;
  dynamic_prompt) run_dynamic_prompt ;;
  *)
    printf 'unknown mock_plugin mode: %s\n' "$mode" >&2
    exit 1
    ;;
esac
