#!/usr/bin/env bash

# ==================================================================================================
# Measure PTY Idle RSS
#
# Launch a command inside a PTY via `script`, sample its resident set size (in KiB) after
# `wait_sec` seconds, tear down the session, and print the sampled KiB value.
#
# Usage: measure-pty-idle-rss.sh <is_macos> <wait_sec> <linux_cmd> <binary> [args...]
# ==================================================================================================

set -euo pipefail

is_macos="$1"
wait_sec="$2"
linux_cmd="$3"
shift 3

child_pid=""
script_pid=""
cleaned=0

find_child_pid() {
  ps -eo pid=,ppid= | awk -v p="$1" '$2 == p && !found { print $1; found = 1 }'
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

if [[ "$is_macos" == "true" ]]; then
  script_args=(/dev/null "$@")
else
  script_args=(-c "$linux_cmd" /dev/null)
fi

SHELL=/bin/sh TERM=xterm-256color script -q "${script_args[@]}" </dev/null >/dev/null 2>&1 &
script_pid=$!
trap cleanup EXIT INT TERM

sleep "$wait_sec"

child_pid="$(find_child_pid "$script_pid")"
rss=""
if [[ -n "$child_pid" ]]; then
  rss="$(ps -o rss= -p "$child_pid" 2>/dev/null || true)"
  rss="${rss//[[:space:]]/}"
fi

cleanup
printf '%s\n' "$rss"
