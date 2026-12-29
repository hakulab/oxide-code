#!/usr/bin/env bash
# Offline smoke check verifying bundled resource packages (default and essentials)
# for an installed or packaged ox binary.
#
# Requires OX_BIN pointing to the ox binary to verify. Optional JQ_BIN overrides jq.

set -euo pipefail

: "${OX_BIN:?OX_BIN must be set to the ox binary path}"
JQ_BIN="${JQ_BIN:-jq}"

if [[ "$OX_BIN" != /* ]]; then
  OX_BIN="$(cd "$(dirname "$OX_BIN")" && pwd)/$(basename "$OX_BIN")"
fi

if tmp_dir="$(mktemp -d /tmp/ox-bundled.XXXXXX 2>/dev/null)"; then
  :
else
  tmp_dir="$(mktemp -d)"
fi

workdir="$tmp_dir/work"
sock="$tmp_dir/d.sock"
daemon_started=0

fail() {
  printf 'check-bundled-resources: %s\n' "$*" >&2
  exit 1
}

cleanup() {
  if [[ "$daemon_started" -eq 1 ]]; then
    "$OX_BIN" daemon stop \
      --force \
      --socket "$sock" \
      >/dev/null 2>&1 || true
  fi
  rm -rf "$tmp_dir"
}

run_acp_commands() {
  local label="$1"
  shift

  local req_init req_new req_shutdown
  local acp_out="$tmp_dir/acp.stdout"
  local acp_err="$tmp_dir/acp.stderr"
  local commands_json

  req_init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}'
  # shellcheck disable=SC2016
  req_new="$("$JQ_BIN" -nc --arg cwd "$workdir" '{jsonrpc:"2.0",id:2,method:"session/new",params:{cwd:$cwd}}')"
  req_shutdown='{"jsonrpc":"2.0","id":3,"method":"shutdown","params":{}}'

  if ! printf '%s\n%s\n%s\n' "$req_init" "$req_new" "$req_shutdown" \
    | "$OX_BIN" acp "$@" \
      >"$acp_out" \
      2>"$acp_err"; then
    cat "$acp_err" >&2 || true
    fail "$label: ox acp exited non-zero"
  fi

  commands_json="$(
    "$JQ_BIN" -cs \
      '[.[] | select(.method == "session/update" and .params.update.sessionUpdate == "available_commands_update") | .params.update.availableCommands] | last // empty' \
      "$acp_out"
  )"
  if [[ -z "$commands_json" ]]; then
    cat "$acp_err" >&2 || true
    cat "$acp_out" >&2 || true
    fail "$label: missing available_commands_update notification"
  fi

  printf '%s\n' "$commands_json"
}

assert_command_count() {
  local label="$1"
  local commands_json="$2"
  local name="$3"
  local expected="$4"
  local actual

  # shellcheck disable=SC2016
  actual="$(
    printf '%s\n' "$commands_json" \
      | "$JQ_BIN" -r \
        --arg name "$name" \
        '[.[] | select(.name == $name)] | length'
  )"
  if [[ "$actual" != "$expected" ]]; then
    fail "$label: expected $expected '$name' command(s), found $actual"
  fi
}

assert_command_description() {
  local label="$1"
  local commands_json="$2"
  local name="$3"
  local expected="$4"
  local actual

  # shellcheck disable=SC2016
  actual="$(
    printf '%s\n' "$commands_json" \
      | "$JQ_BIN" -r \
        --arg name "$name" \
        '[.[] | select(.name == $name)][0].description // ""'
  )"
  if [[ "$actual" != "$expected" ]]; then
    fail "$label: expected '$name' description '$expected', found '$actual'"
  fi
}

trap cleanup EXIT

if [[ "${#sock}" -ge 90 ]]; then
  fail "daemon socket path exceeds 89 bytes: $sock"
fi

mkdir -p \
  "$workdir" \
  "$tmp_dir/home" \
  "$tmp_dir/cfg" \
  "$tmp_dir/data" \
  "$tmp_dir/state" \
  "$tmp_dir/cache" \
  "$tmp_dir/run"
chmod 700 "$tmp_dir/run"

export HOME="$tmp_dir/home"
export XDG_CONFIG_HOME="$tmp_dir/cfg"
export XDG_DATA_HOME="$tmp_dir/data"
export XDG_STATE_HOME="$tmp_dir/state"
export XDG_CACHE_HOME="$tmp_dir/cache"
export XDG_RUNTIME_DIR="$tmp_dir/run"

unset OX_CONFIG OX_DAEMON_SOCKET OX_NO_DAEMON XDG_DATA_DIRS

cd "$workdir"

# 1. Zero-config doctor check
doctor_json="$tmp_dir/doctor.json"
doctor_err="$tmp_dir/doctor.stderr"
if ! "$OX_BIN" doctor --json >"$doctor_json" 2>"$doctor_err"; then
  cat "$doctor_err" >&2 || true
  cat "$doctor_json" >&2 || true
  fail "doctor: ox doctor --json exited non-zero"
fi

if ! "$JQ_BIN" -e '
  (.checks[] | select(.name == "packages"))
  | .status == "pass"
  and ((.details // []) | any(test("^bundled: default([[:space:]]|$)")))
  and ((.details // []) | any(test("^bundled: essentials([[:space:]]|$)")))
' "$doctor_json" >/dev/null; then
  cat "$doctor_json" >&2
  fail "doctor: packages check did not pass with bundled default and essentials"
fi

if ! "$JQ_BIN" -e '
  (.checks[] | select(.name == "skills"))
  | .status == "pass"
  and (((.details // []) | length) == 0)
' "$doctor_json" >/dev/null; then
  cat "$doctor_json" >&2
  fail "doctor: skills check did not pass with zero diagnostics"
fi

# Minimal offline config for ACP and daemon parity checks
mock_cfg="$tmp_dir/mock-config.toml"
cat >"$mock_cfg" <<'EOF'
default_model = "smoke"

[providers.mock]
wire = "anthropic"
base_url = "http://127.0.0.1:9"
api_key = "smoke-test-key"
no_proxy = true

[models.smoke]
provider = "mock"
model = "test-model"
EOF

# 2. Standalone ACP discovery
standalone_cmds="$(
  run_acp_commands "standalone acp" \
    --no-daemon \
    --config "$mock_cfg"
)"
assert_command_count "standalone acp" "$standalone_cmds" "insights" 1
assert_command_count "standalone acp" "$standalone_cmds" "feedback" 1

# 3. Daemon ACP parity
daemon_started=1
OX_CONFIG="$mock_cfg" "$OX_BIN" daemon start \
  --socket "$sock" \
  --no-session \
  --trust \
  >/dev/null

daemon_cmds="$(
  run_acp_commands "daemon acp" \
    --daemon \
    --socket "$sock"
)"
assert_command_count "daemon acp" "$daemon_cmds" "insights" 1
assert_command_count "daemon acp" "$daemon_cmds" "feedback" 1

"$OX_BIN" daemon stop --socket "$sock" >/dev/null
daemon_started=0

# 4. Local user skill shadowing
shadow_dir="$XDG_CONFIG_HOME/ox/skills/insights"
mkdir -p "$shadow_dir"
cat >"$shadow_dir/SKILL.md" <<'EOF'
---
name: insights
description: local shadow insights
---

Local shadow body.
EOF

shadow_cmds="$(
  run_acp_commands "shadowed acp" \
    --no-daemon \
    --config "$mock_cfg"
)"
assert_command_count "shadowed acp" "$shadow_cmds" "insights" 1
assert_command_description "shadowed acp" "$shadow_cmds" "insights" "local shadow insights"
