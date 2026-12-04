#!/bin/sh
IFS= read -r _
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"name":"sh-hang","version":"0.1.0","tools":[{"name":"hang","description":"Hangs","input_schema":{"type":"object"}}]}}'
exec sleep 60
