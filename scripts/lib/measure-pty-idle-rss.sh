#!/usr/bin/env bash

# Measure a command's idle resident set size in KiB inside a PTY.

set -euo pipefail

usage() {
  cat <<'EOF'
Usage: measure-pty-idle-rss.sh [OPTIONS] <wait_sec> <command> [args...]

Measure a command's idle resident set size in KiB inside a PTY.

Options:
  -h, --help  Show this help message and exit.
EOF
}

find_child_pid() {
  ps -eo pid=,ppid= \
    | awk -v p="$1" '$2 == p && !found { print $1; found = 1 }'
}

signal_processes() {
  local sig="$1"
  if [[ -n "$child_pid" ]]; then
    kill "-$sig" "$child_pid" 2>/dev/null || true
  fi
  kill "-$sig" "$script_pid" 2>/dev/null || true
}

cleanup() {
  if [[ "$cleaned" -eq 1 ]]; then
    return
  fi
  cleaned=1
  trap '' INT TERM
  if [[ -n "$sleep_pid" ]]; then
    kill "$sleep_pid" 2>/dev/null || true
    wait "$sleep_pid" 2>/dev/null || true
  fi
  if [[ -n "$script_pid" ]]; then
    if [[ -z "$child_pid" ]]; then
      child_pid="$(find_child_pid "$script_pid")"
    fi
    signal_processes TERM
    sleep 0.2
    signal_processes KILL
    wait "$script_pid" 2>/dev/null || true
  fi
}

while [[ "$#" -gt 0 ]]; do
  case "$1" in
    -h | --help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    -*)
      printf 'measure-pty-idle-rss.sh: unknown option: %s\n' "$1" >&2
      usage >&2
      exit 2
      ;;
    *)
      break
      ;;
  esac
done

if [[ "$#" -lt 2 ]]; then
  usage >&2
  exit 2
fi

wait_sec="$1"
shift

child_pid=""
script_pid=""
sleep_pid=""
cleaned=0

if [[ "$(uname -s)" == "Darwin" ]]; then
  script_args=(/dev/null "$@")
else
  printf -v quoted_cmd '%q ' "$@"
  script_args=(-c "exec ${quoted_cmd% }" /dev/null)
fi

SHELL="$BASH" TERM=xterm-256color script -q "${script_args[@]}" </dev/null >/dev/null 2>&1 &
script_pid="$!"
trap cleanup EXIT
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

sleep "$wait_sec" &
sleep_pid="$!"
wait "$sleep_pid"
sleep_pid=""

child_pid="$(find_child_pid "$script_pid")"
rss=""
if [[ -n "$child_pid" ]]; then
  rss="$(
    ps \
      -o rss= \
      -p "$child_pid" \
      2>/dev/null \
      || true
  )"
  rss="${rss//[[:space:]]/}"
fi

cleanup
printf '%s\n' "$rss"
