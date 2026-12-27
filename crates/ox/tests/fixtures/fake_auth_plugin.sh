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

mode="ok"
log_path=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --mode)
      mode="$2"
      shift 2
      ;;
    --log)
      log_path="$2"
      shift 2
      ;;
    *)
      printf 'unknown argument: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

while IFS= read -r line; do
  if [ -n "$log_path" ]; then
    printf '%s\n' "$line" >>"$log_path"
  fi
  id="$(extract_id "$line")"
  case "$line" in
    *'"method":"initialize"'*)
      if [ "$mode" = "no-cap" ]; then
        reply "$id" '{"name":"auth-mock","version":"0.1.0","protocol_version":1,"capabilities":{"provider_auth":false}}'
      else
        reply "$id" '{"name":"auth-mock","version":"0.1.0","protocol_version":1,"capabilities":{"provider_auth":true}}'
      fi
      ;;
    *'"method":"auth/login"'*)
      if [ "$mode" = "unauthenticated" ]; then
        reply "$id" '{"authenticated":false,"message":"user declined"}'
      else
        printf '{"jsonrpc":"2.0","method":"auth/challenge","params":{"message":"Open the verification URL","verification_url":"https://auth.example.test/device","user_code":"TEST-1234"}}\n'
        reply "$id" '{"authenticated":true,"account_id":"acct_42","account_label":"alice@example.test","expires_at":1798387200}'
      fi
      ;;
    *'"method":"auth/status"'*)
      reply "$id" '{"authenticated":true,"account_id":"acct_42","account_label":"alice@example.test","expires_at":1798387200,"detail":"active subscription"}'
      ;;
    *'"method":"auth/logout"'*)
      if [ "$mode" = "no-credentials" ]; then
        reply "$id" '{"logged_out":false}'
      else
        reply "$id" '{"logged_out":true,"message":"Cleared credentials for auth-mock."}'
      fi
      ;;
    *'"method":"shutdown"'*)
      reply "$id" '{}'
      exit 0
      ;;
  esac
done
