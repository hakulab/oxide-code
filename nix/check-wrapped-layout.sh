#!/usr/bin/env bash

# Offline check verifying wrapped ox output layout, extraWrapperArgs runtime
# execution, scoped plugin resolution, and custom resource package discovery.
# Requires OX_DEFAULT and OX_CUSTOM.

set -euo pipefail

fail() {
  printf 'check-wrapped-layout: %s\n' "$*" >&2
  exit 1
}

cleanup() {
  rm -rf "$tmp_dir"
}

assert_bin_only_ox() {
  local label="$1"
  local pkg_dir="$2"
  local entries

  entries="$(ls -1A "$pkg_dir/bin")"
  if [[ "$entries" != "ox" ]]; then
    fail "$label: expected only 'ox' in $pkg_dir/bin, found: $entries"
  fi
}

run_doctor() {
  local label="$1"
  local bin="$2"
  local out_json="$3"
  local out_err="$4"

  if ! "$bin" doctor --json >"$out_json" 2>"$out_err"; then
    cat "$out_err" >&2
    cat "$out_json" >&2
    fail "$label: ox doctor --json exited non-zero"
  fi
}

assert_plugin_tools() {
  local label="$1"
  local doctor_json="$2"

  if ! jq -e '
    (.checks[] | select(.name == "plugin:tools"))
    | .status == "pass"
    and ((.details // []) | any(test("^command: /nix/store/.*/bin/ox-plugin-tools$")))
  ' "$doctor_json" >/dev/null; then
    cat "$doctor_json" >&2
    fail "$label: plugin:tools check did not pass with a /nix/store/ binary"
  fi
}

: "${OX_DEFAULT:?OX_DEFAULT must be set to the default wrapped ox package}"
: "${OX_CUSTOM:?OX_CUSTOM must be set to the custom mkOx test package}"

tmp_dir="$(mktemp -d /tmp/ox-wrapped-layout.XXXXXX 2>/dev/null || mktemp -d)"
trap cleanup EXIT

assert_bin_only_ox "default" "$OX_DEFAULT"
assert_bin_only_ox "custom" "$OX_CUSTOM"

marker_file="$tmp_dir/marker"
if ! OX_WRAPPER_MARKER="$marker_file" "$OX_CUSTOM/bin/ox" --version >/dev/null; then
  fail "custom: ox --version exited non-zero"
fi

if [[ ! -f "$marker_file" ]] || [[ "$(<"$marker_file")" != "ok" ]]; then
  fail "custom: extraWrapperArgs --run hook did not write expected marker"
fi

mkdir -p \
  "$tmp_dir/work" \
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

unset \
  OX_CONFIG \
  OX_DAEMON_SOCKET \
  OX_LOG \
  OX_LOG_STDERR \
  OX_NO_DAEMON \
  RUST_LOG \
  XDG_DATA_DIRS

cd "$tmp_dir/work"

default_doctor_json="$tmp_dir/default-doctor.json"
default_doctor_err="$tmp_dir/default-doctor.stderr"
run_doctor "default" "$OX_DEFAULT/bin/ox" "$default_doctor_json" "$default_doctor_err"
assert_plugin_tools "default" "$default_doctor_json"

custom_doctor_json="$tmp_dir/custom-doctor.json"
custom_doctor_err="$tmp_dir/custom-doctor.stderr"
run_doctor "custom" "$OX_CUSTOM/bin/ox" "$custom_doctor_json" "$custom_doctor_err"
assert_plugin_tools "custom" "$custom_doctor_json"

if ! jq -e '
  (.checks[] | select(.name == "packages"))
  | .status == "pass"
  and ((.details // []) | any(test("^bundled: custom-smoke([[:space:]]|$)")))
' "$custom_doctor_json" >/dev/null; then
  cat "$custom_doctor_json" >&2
  fail "custom: packages check did not discover bundled custom-smoke package"
fi
