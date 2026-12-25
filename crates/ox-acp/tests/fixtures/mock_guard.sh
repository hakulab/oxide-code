#!/bin/sh
# Minimal JSON-RPC plugin stub for plugin lifecycle tests.
# Usage: mock_guard.sh <fail-marker-path> <manifest-json-path>

set -eu

[ "$#" -eq 2 ] || exit 2
fail_marker=$1
manifest_path=$2

if [ -f "$fail_marker" ]; then
	exit 1
fi

manifest=$(cat "$manifest_path")
while IFS= read -r line; do
	case "$line" in
		*'"method":"initialize"'*)
			printf '{"jsonrpc":"2.0","id":1,"result":%s}\n' "$manifest"
			;;
		*'"method":"command/list"'*)
			id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
			printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"not found"}}\n' "$id"
			;;
		*'"method":"shutdown"'*)
			id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
			printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
			exit 0
			;;
	esac
done
