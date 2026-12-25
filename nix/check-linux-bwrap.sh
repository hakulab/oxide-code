# shellcheck shell=bash

grep -aFq -- "$BWRAP_BIN" "$OX_CORE/bin/ox"
grep -aFq -- ".ox-wrapped_" "$OX_DEFAULT/bin/ox"
grep -aFq -- "$BWRAP_BIN" "$OX_DEFAULT/bin/.ox-wrapped_"
"$OX_CORE/bin/ox" --version >/dev/null
"$OX_DEFAULT/bin/ox" --version >/dev/null
touch "${out:?}"
