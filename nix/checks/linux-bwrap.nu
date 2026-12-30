# ==================================================================================================
# Linux Bubblewrap Wrapper Check
# ==================================================================================================

use std/assert

# Verify core ox embeds bubblewrap on PATH and wrapped ox delegates to core ox.
def main []: nothing -> nothing {
  let core_bin = ($env.OX_CORE | path join "bin/ox")
  let default_bin = ($env.OX_DEFAULT | path join "bin/ox")

  let bwrap_offset = (
    open --raw $core_bin
    | into binary
    | bytes index-of ($env.BWRAP_BIN | into binary)
  )
  assert ($bwrap_offset >= 0)

  let core_offset = (
    open --raw $default_bin
    | into binary
    | bytes index-of ($core_bin | into binary)
  )
  assert ($core_offset >= 0)

  let core_version = (
    ^$core_bin --version
    | complete
  )
  assert equal $core_version.exit_code 0 $core_version.stderr

  let default_version = (
    ^$default_bin --version
    | complete
  )
  assert equal $default_version.exit_code 0 $default_version.stderr
}
