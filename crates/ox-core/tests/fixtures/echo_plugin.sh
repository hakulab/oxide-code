#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"name":"sh-echo","version":"0.1.0","tools":[{"name":"env_echo","description":"Echoes OX_TEST_ENV","input_schema":{"type":"object"}}]}}'
      ;;
    *'"method":"tool/call"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":"env=%s","is_error":false}}\n' "$id" "$OX_TEST_ENV"
      ;;
    *'"method":"shutdown"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      exit 0
      ;;
  esac
done
