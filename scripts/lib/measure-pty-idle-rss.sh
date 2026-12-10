#!/bin/sh
# Launch a command inside a PTY via `script`, sample its resident set size (in KiB)
# after `wait_sec` seconds, tear down the session, and print the sampled KiB value.
#
# Usage: measure-pty-idle-rss.sh <is_macos> <wait_sec> <linux_cmd> <binary> [args...]

set -eu

is_macos="$1"
wait_sec="$2"
linux_cmd="$3"
shift 3

child_pid=""
script_pid=""
cleaned=0

cleanup() {
  if [ "$cleaned" -eq 1 ]; then
    return
  fi
  cleaned=1
  if [ -n "$script_pid" ]; then
    if [ -z "$child_pid" ]; then
      child_pid="$(ps -eo pid=,ppid= | awk -v p="$script_pid" '$2 == p { print $1; exit }')"
    fi
    if [ -n "$child_pid" ]; then
      kill -TERM "$child_pid" 2>/dev/null || true
    fi
    kill -TERM "$script_pid" 2>/dev/null || true
    sleep 0.2
    if [ -n "$child_pid" ]; then
      kill -KILL "$child_pid" 2>/dev/null || true
    fi
    kill -KILL "$script_pid" 2>/dev/null || true
    wait "$script_pid" 2>/dev/null || true
  fi
}

if [ "$is_macos" = "true" ]; then
  TERM=xterm-256color script -q /dev/null "$@" </dev/null >/dev/null 2>&1 &
else
  SHELL=/bin/sh TERM=xterm-256color script -q -c "$linux_cmd" /dev/null </dev/null >/dev/null 2>&1 &
fi
script_pid=$!
trap cleanup EXIT INT TERM

sleep "$wait_sec"

child_pid="$(ps -eo pid=,ppid= | awk -v p="$script_pid" '$2 == p { print $1; exit }')"
rss=""
if [ -n "$child_pid" ]; then
  rss="$(ps -o rss= -p "$child_pid" 2>/dev/null | tr -d ' ')"
fi

cleanup
printf '%s\n' "$rss"
