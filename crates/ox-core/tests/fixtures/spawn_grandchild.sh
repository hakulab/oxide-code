#!/bin/sh
set -eu
sleep 30 &
printf '%s\n' "$!" >"$1"
wait
