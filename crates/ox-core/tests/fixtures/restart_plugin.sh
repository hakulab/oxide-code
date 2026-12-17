#!/bin/sh
# Usage: restart_plugin.sh <plugin_name> <count_file> [--fail-spawns <min>-<max>] [--crash-first-tool] [--exit-after-first-init] [--hang-init-after-first <marker_file>] [--content-prefix <prefix>] [--with-ping-tool]

set -eu

plugin_name="$1"
count_file="$2"
shift 2

fail_min=0
fail_max=0
crash_first_tool=0
exit_after_first_init=0
hang_init_marker=
content_prefix="ok"
tools_json=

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
    --content-prefix)
      content_prefix="$2"
      shift 2
      ;;
    --with-ping-tool)
      tools_json=',"tools":[{"name":"ping","description":"Ping","input_schema":{"type":"object"}}]'
      shift
      ;;
    *)
      printf 'unexpected argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

count=0
if [ -f "$count_file" ]; then
  count=$(cat "$count_file")
fi
count=$((count + 1))
printf '%s' "$count" >"$count_file"

if [ "$fail_min" -gt 0 ] && [ "$count" -ge "$fail_min" ] && [ "$count" -le "$fail_max" ]; then
  exit 1
fi

if [ -n "$hang_init_marker" ] && [ "$count" -ge 2 ]; then
  printf 'started' >"$hang_init_marker"
  sleep 30
  exit 0
fi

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

while IFS= read -r line; do
  id=$(extract_id "$line")
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"name":"%s","version":"0.1.0"%s}}\n' \
        "$id" "$plugin_name" "$tools_json"
      if [ "$exit_after_first_init" -eq 1 ] && [ "$count" -eq 1 ]; then
        exit 0
      fi
      ;;
    *'"method":"tool/call"'*)
      if [ "$crash_first_tool" -eq 1 ] && [ "$count" -eq 1 ]; then
        exit 1
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":"%s-%s"}}\n' \
        "$id" "$content_prefix" "$count"
      ;;
    *'"method":"shutdown"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      exit 0
      ;;
  esac
done
