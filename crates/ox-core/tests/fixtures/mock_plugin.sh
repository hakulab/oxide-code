#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"name":"demo","version":"0.1.0","tools":[{"name":"echo_tool","description":"Echo input","input_schema":{"type":"object"}}],"commands":[{"name":"hello","description":"Say hello","default_keybinding":"ctrl+h"}]}}\n'
      ;;
    *'"method":"tool/call"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"content":"tool ok","is_error":false}}\n'
      ;;
    *'"method":"command/execute"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"status":"ran","env":"%s"}}\n' "$PLUGIN_TEST_ENV"
      ;;
    *'"method":"shutdown"'*)
      printf '{"jsonrpc":"2.0","id":4,"result":{}}\n'
      exit 0
      ;;
  esac
done
