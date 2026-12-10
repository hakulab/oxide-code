#!/bin/sh
# Usage: spawn_grandchild.sh [--trapped <pid_file> | <pid_file>]...

set -eu

while [ $# -gt 0 ]; do
  case "$1" in
    --trapped)
      sh -c 'trap "" TERM; printf "%s\n" "$$" >"$1"; sleep 30' _ "$2" &
      shift 2
      ;;
    *)
      sleep 30 &
      printf '%s\n' "$!" >"$1"
      shift
      ;;
  esac
done
wait
