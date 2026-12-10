#!/bin/sh
set -eu
if [ $# -ge 2 ]; then
  sleep 30 &
  printf '%s\n' "$!" >"$1"
  trapped_pid_file=$2
else
  trapped_pid_file=$1
fi
sh -c 'trap "" TERM; printf "%s\n" "$$" >"$1"; sleep 30' _ "$trapped_pid_file" &
wait
