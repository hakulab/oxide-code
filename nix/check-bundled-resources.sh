#!/usr/bin/env bash

# Offline packaging smoke check verifying that an installed or packaged ox
# binary discovers the bundled default and essentials resource packages and
# their skills via ox doctor --json. Requires OX_BIN.

set -euo pipefail

: "${OX_BIN:?OX_BIN must be set to the ox binary path}"

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT

mkdir -p "$tmp_dir/home" "$tmp_dir/cfg" "$tmp_dir/data" "$tmp_dir/state" "$tmp_dir/cache" "$tmp_dir/work"

export HOME="$tmp_dir/home"
export XDG_CONFIG_HOME="$tmp_dir/cfg"
export XDG_DATA_HOME="$tmp_dir/data"
export XDG_STATE_HOME="$tmp_dir/state"
export XDG_CACHE_HOME="$tmp_dir/cache"
unset OX_CONFIG XDG_DATA_DIRS

cd "$tmp_dir/work"

"$OX_BIN" doctor --json | jq -e '
  ((.checks[] | select(.name == "packages"))
    | .status == "pass"
    and ((.details // []) | any(test("^bundled: default([[:space:]]|$)")))
    and ((.details // []) | any(test("^bundled: essentials([[:space:]]|$)"))))
  and ((.checks[] | select(.name == "skills"))
    | .status == "pass"
    and (((.details // []) | length) == 0)
    and ((.summary | capture("^(?<n>[0-9]+) skill\\(s\\) discovered$").n | tonumber) >= 2))
' >/dev/null
