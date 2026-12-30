#!/usr/bin/env nu

# Linux Nix sandbox check verifying that ox embeds bubblewrap on PATH and that
# the default wrapped ox delegates to the core ox binary.
# Requires BWRAP_BIN, OX_CORE, and OX_DEFAULT.

use std/assert

def main []: nothing -> nothing {
  let core_bin = ($env.OX_CORE | path join "bin/ox")
  let default_bin = ($env.OX_DEFAULT | path join "bin/ox")

  assert ((open --raw $core_bin | into binary | bytes index-of ($env.BWRAP_BIN | into binary)) >= 0)
  assert ((open --raw $default_bin | into binary | bytes index-of ($core_bin | into binary)) >= 0)

  assert equal (^$core_bin --version | complete | get exit_code) 0
  assert equal (^$default_bin --version | complete | get exit_code) 0
}
