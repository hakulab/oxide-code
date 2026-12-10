#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"name":"sh-cancel","version":"0.1.0","tools":[{"name":"hang","description":"Hangs","input_schema":{"type":"object"}},{"name":"ping","description":"Pings","input_schema":{"type":"object"}}]}}'
      ;;
    *'"method":"$/cancelRequest"'*)
      printf '%s\n' "$line" >>"$OX_CANCEL_LOG"
      ;;
    *'"name":"ping"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"content":"pong-after-timeout","is_error":false}}'
      ;;
    *'"method":"shutdown"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{}}'
      exit 0
      ;;
  esac
done
