#!/bin/sh
IFS= read -r _
sleep 30 &
printf '%s\n' "$!" >"$OX_PID_FILE"
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"name":"sh-drop-gc","version":"0.1.0"}}'
wait
