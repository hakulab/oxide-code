# shellcheck shell=bash

grep -aFq -- "$BWRAP_BIN" "$OX_CORE/bin/ox"
grep -aFq -- "$OX_CORE/bin/ox" "$OX_DEFAULT/bin/ox"
"$OX_CORE/bin/ox" --version >/dev/null
"$OX_DEFAULT/bin/ox" --version >/dev/null
touch "${out:?}"
