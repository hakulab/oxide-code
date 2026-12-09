#!/bin/sh
set -eu

counter_file=$1
prefix=$2

if [ -r "$counter_file" ]; then
  count=$(cat "$counter_file")
else
  count=0
fi

count=$((count + 1))
printf '%d\n' "$count" >"$counter_file"
printf '%s-%d\n' "$prefix" "$count"
