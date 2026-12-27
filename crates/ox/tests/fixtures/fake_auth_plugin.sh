#!/bin/sh
# Minimal stdio JSON-RPC provider-auth plugin double for CLI auth tests.

set -eu

extract_id() {
  rest="${1#*\"id\":}"
  rest="${rest#"${rest%%[![:space:]]*}"}"
  printf '%s' "${rest%%[!0-9]*}"
}

reply() {
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}

while IFS= read -r line; do
  id="$(extract_id "$line")"
  case "$line" in
    *'"method":"initialize"'*)
      reply "$id" '{"name":"auth-mock","version":"0.1.0","protocol_version":1,"capabilities":{"provider_auth":true}}'
      ;;
    *'"method":"auth/login"'*)
      printf '{"jsonrpc":"2.0","method":"auth/challenge","params":{"message":"Open the verification URL","verification_url":"https://auth.example.test/device","user_code":"TEST-1234"}}\n'
      reply "$id" '{"authenticated":true,"account_id":"acct_42","account_label":"alice@example.test","expires_at":1798387200}'
      ;;
    *'"method":"auth/status"'*)
      reply "$id" '{"authenticated":true,"account_id":"acct_42","account_label":"alice@example.test","expires_at":1798387200,"detail":"active subscription"}'
      ;;
    *'"method":"auth/logout"'*)
      reply "$id" '{"logged_out":true,"message":"Cleared credentials for auth-mock."}'
      ;;
    *'"method":"shutdown"'*)
      reply "$id" '{}'
      exit 0
      ;;
  esac
done
