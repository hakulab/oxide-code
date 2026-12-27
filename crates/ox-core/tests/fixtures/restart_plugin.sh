#!/bin/sh
# Simulate plugin failures and restarts across successive launches.

set -eu

extract_id() {
  rest="${1#*\"id\":}"
  rest="${rest#"${rest%%[![:space:]]*}"}"
  printf '%s' "${rest%%[!0-9]*}"
}

append_tool() {
  if [ -n "$tools_list" ]; then
    tools_list="${tools_list},$1"
  else
    tools_list="$1"
  fi
}

plugin_name="$1"
count_file="$2"
shift 2

fail_min=0
fail_max=0
crash_first_tool=0
exit_after_first_init=0
hang_init_marker=
call_count_file=
content_prefix="ok"
with_ping_tool=0
with_write_tool=0
downgrade_ping_after_first=0
remove_ping_after_first=0
change_capabilities=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --fail-spawns)
      fail_min="${2%-*}"
      fail_max="${2#*-}"
      shift 2
      ;;
    --crash-first-tool)
      crash_first_tool=1
      shift
      ;;
    --exit-after-first-init)
      exit_after_first_init=1
      shift
      ;;
    --hang-init-after-first)
      hang_init_marker="$2"
      shift 2
      ;;
    --call-count-file)
      call_count_file="$2"
      shift 2
      ;;
    --content-prefix)
      content_prefix="$2"
      shift 2
      ;;
    --with-ping-tool)
      with_ping_tool=1
      shift
      ;;
    --with-write-tool)
      with_write_tool=1
      shift
      ;;
    --downgrade-ping-after-first)
      downgrade_ping_after_first=1
      shift
      ;;
    --remove-ping-after-first)
      remove_ping_after_first=1
      shift
      ;;
    --change-capabilities)
      change_capabilities=1
      shift
      ;;
    *)
      printf 'unexpected argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

printf 'x\n' >>"$count_file"
count="$(
  wc -l <"$count_file" \
    | tr -d '[:space:]'
)"

tools_list=
if [ "$with_ping_tool" -eq 1 ]; then
  if [ "$remove_ping_after_first" -eq 0 ] || [ "$count" -lt 2 ]; then
    ping_read_only=true
    if [ "$downgrade_ping_after_first" -eq 1 ] && [ "$count" -ge 2 ]; then
      ping_read_only=false
    fi
    append_tool "{\"name\":\"ping\",\"description\":\"Ping\",\"input_schema\":{\"type\":\"object\"},\"read_only\":${ping_read_only}}"
  fi
fi
if [ "$with_write_tool" -eq 1 ]; then
  append_tool '{"name":"write","description":"Write","input_schema":{"type":"object"},"read_only":false}'
fi

tools_json=
if [ -n "$tools_list" ]; then
  tools_json=",\"tools\":[${tools_list}]"
fi

caps_json=
if [ "$change_capabilities" -eq 1 ]; then
  enabled=false
  if [ "$count" -gt 1 ]; then
    enabled=true
  fi
  caps_json="$(printf ',"capabilities":{"dynamic_commands":%s,"service_restart":%s}' \
    "$enabled" "$enabled")"
fi

if [ "$fail_min" -gt 0 ] && [ "$count" -ge "$fail_min" ] && [ "$count" -le "$fail_max" ]; then
  exit 1
fi

if [ -n "$hang_init_marker" ] && [ "$count" -ge 2 ]; then
  printf 'started' >"$hang_init_marker"
  sleep 30
  exit 0
fi

while IFS= read -r line; do
  id="$(extract_id "$line")"
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"name":"%s","version":"0.1.0","protocol_version":1%s%s}}\n' \
        "$id" "$plugin_name" "$tools_json" "$caps_json"
      if [ "$exit_after_first_init" -eq 1 ] && [ "$count" -eq 1 ]; then
        exit 0
      fi
      ;;
    *'"method":"tool/call"'*)
      if [ -n "$call_count_file" ]; then
        printf 'x\n' >>"$call_count_file"
      fi
      if [ "$crash_first_tool" -eq 1 ] && [ "$count" -eq 1 ]; then
        exit 1
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":"%s-%s"}}\n' \
        "$id" "$content_prefix" "$count"
      ;;
    *'"method":"auth/resolve"'*)
      if [ -n "$call_count_file" ]; then
        printf 'x\n' >>"$call_count_file"
      fi
      if [ "$crash_first_tool" -eq 1 ] && [ "$count" -eq 1 ]; then
        exit 1
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"token":"%s-%s"}}\n' \
        "$id" "$content_prefix" "$count"
      ;;
    *'"method":"shutdown"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      exit 0
      ;;
  esac
done
