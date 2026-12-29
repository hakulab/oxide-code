#!/bin/sh
# Simulate plugin interactions for CLI integration tests.

set -eu

extract_id() {
  rest="${1#*\"id\":}"
  rest="${rest#"${rest%%[![:space:]]*}"}"
  printf '%s' "${rest%%[!0-9]*}"
}

reply() {
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}

reply_error() {
  printf '{"jsonrpc":"2.0","id":%s,"error":{"code":%s,"message":"%s"}}\n' "$1" "$2" "$3"
}

run_echo_shutdown() {
  shutdown_path="$1"
  while IFS= read -r line; do
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"demo","version":"0.1.0","protocol_version":1,"tools":[{"name":"echo_plugin","description":"Echo text","input_schema":{"type":"object"}}]}'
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
  mutated_path="$1"
  host_log_ack_path="$2"
  while IFS= read -r line; do
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"ext","version":"0.1.0","protocol_version":1,"tools":[{"name":"echo_plugin","description":"Echo text","input_schema":{"type":"object"}}],"hooks":[{"event":"PreToolUse","matchers":["echo_plugin"]}]}'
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
  prompt_path="$1"
  shutdown_path="$2"
  plugin_name="${3-chat-plugin}"

  while IFS= read -r line; do
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" "{\"name\":\"$plugin_name\",\"version\":\"0.1.0\",\"protocol_version\":1,\"capabilities\":{\"dynamic_prompt_sections\":true}}"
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
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"dyn-prompt","version":"0.1.0","protocol_version":1}'
        ;;
      *'"method":"prompt/sections"'*)
        cwd="$(
          printf '%s\n' "$line" \
            | sed -n 's/.*"cwd":"\([^"]*\)".*/\1/p'
        )"
        reply "$id" "{\"sections\":[{\"name\":\"dynamic\",\"content\":\"DYNAMIC_CWD=$cwd\"}]}"
        ;;
      *'"method":"shutdown"'*)
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

run_slow_shutdown() {
  shutdown_path="$1"
  while IFS= read -r line; do
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" '{"name":"slow-stop","version":"0.1.0","protocol_version":1}'
        ;;
      *'"method":"prompt/sections"'*)
        reply_error "$id" -32601 "method not found"
        ;;
      *'"method":"shutdown"'*)
        sleep 0.25
        touch "$shutdown_path"
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

run_barrier_wait_init() {
  fifo_path="$1"
  shutdown_path="$2"
  plugin_name="${3-barrier-wait}"

  while IFS= read -r line; do
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        IFS= read -r _ < "$fifo_path"
        reply "$id" "{\"name\":\"$plugin_name\",\"version\":\"0.1.0\",\"protocol_version\":1}"
        ;;
      *'"method":"shutdown"'*)
        touch "$shutdown_path"
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

run_barrier_signal_shutdown() {
  fifo_path="$1"
  shutdown_path="$2"
  plugin_name="${3-barrier-signal}"

  while IFS= read -r line; do
    id="$(extract_id "$line")"
    case "$line" in
      *'"method":"initialize"'*)
        reply "$id" "{\"name\":\"$plugin_name\",\"version\":\"0.1.0\",\"protocol_version\":1}"
        ;;
      *'"method":"shutdown"'*)
        touch "$shutdown_path"
        printf 'ready\n' > "$fifo_path"
        reply "$id" '{}'
        exit 0
        ;;
    esac
  done
}

mode="${1-}"
case "$mode:$#" in
  echo_shutdown:2) run_echo_shutdown "$2" ;;
  ext_hook_log:3) run_ext_hook_log "$2" "$3" ;;
  chat_prompt_shutdown:3) run_chat_prompt_shutdown "$2" "$3" ;;
  chat_prompt_shutdown:5)
    [ "$4" = --plugin-name ] || exit 2
    run_chat_prompt_shutdown "$2" "$3" "$5"
    ;;
  dynamic_prompt:1) run_dynamic_prompt ;;
  slow_shutdown:2) run_slow_shutdown "$2" ;;
  barrier_wait_init:3) run_barrier_wait_init "$2" "$3" ;;
  barrier_wait_init:5)
    [ "$4" = --plugin-name ] || exit 2
    run_barrier_wait_init "$2" "$3" "$5"
    ;;
  barrier_signal_shutdown:3) run_barrier_signal_shutdown "$2" "$3" ;;
  barrier_signal_shutdown:5)
    [ "$4" = --plugin-name ] || exit 2
    run_barrier_signal_shutdown "$2" "$3" "$5"
    ;;
  *)
    printf 'invalid mock_plugin arguments for mode: %s\n' "$mode" >&2
    exit 2
    ;;
esac
