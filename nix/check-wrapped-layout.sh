#!/usr/bin/env bash

# Nix sandbox check verifying wrapped ox output layout, extraWrapperArgs
# execution, scoped plugin resolution, and custom resource package discovery.

set -euo pipefail

[ "$(ls -1A "$OX_DEFAULT/bin")" = ox ]
[ "$(ls -1A "$OX_CUSTOM/bin")" = ox ]

OX_WRAPPER_MARKER="$TMPDIR/marker" "$OX_CUSTOM/bin/ox" --version >/dev/null
[ "$(<"$TMPDIR/marker")" = ok ]

export HOME="$TMPDIR/home"
mkdir -p "$HOME"

"$OX_DEFAULT/bin/ox" doctor --json | jq -e '
  (.checks[] | select(.name == "plugin:tools"))
  | .status == "pass"
  and ((.details // []) | any(test("^command: /nix/store/.*/bin/ox-plugin-tools$")))
' >/dev/null

"$OX_CUSTOM/bin/ox" doctor --json | jq -e '
  ((.checks[] | select(.name == "plugin:tools"))
    | .status == "pass"
    and ((.details // []) | any(test("^command: /nix/store/.*/bin/ox-plugin-tools$"))))
  and ((.checks[] | select(.name == "packages"))
    | .status == "pass"
    and ((.details // []) | any(test("^bundled: custom-smoke([[:space:]]|$)"))))
' >/dev/null
