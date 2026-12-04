#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"name":"sh-crash","version":"0.1.0","tools":[{"name":"boom","description":"Crashes","input_schema":{"type":"object"}}]}}'
exit 1
