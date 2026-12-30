#!/usr/bin/env nu

# Nix sandbox check verifying wrapped ox output layout, extraWrapperArgs
# execution, scoped plugin resolution, and custom resource package discovery.
# Requires OX_DEFAULT and OX_CUSTOM.

use std/assert

def check-plugin-tools [checks: table]: nothing -> nothing {
  let check = ($checks | where name == "plugin:tools" | first)
  assert equal $check.status "pass"
  assert (
    $check.details
    | default []
    | any {|line| $line =~ '^command: /nix/store/.*/bin/ox-plugin-tools$' }
  )
}

def main []: nothing -> nothing {
  assert equal (ls --all --short-names ($env.OX_DEFAULT | path join "bin") | get name) ["ox"]
  assert equal (ls --all --short-names ($env.OX_CUSTOM | path join "bin") | get name) ["ox"]

  let marker = ($env.TMPDIR | path join "marker")
  let version = (
    with-env {OX_WRAPPER_MARKER: $marker} {
      ^($env.OX_CUSTOM | path join "bin/ox") --version | complete
    }
  )
  assert equal $version.exit_code 0
  assert equal (open --raw $marker | into string) "ok"

  let home = ($env.TMPDIR | path join "home")
  mkdir $home

  with-env {HOME: $home} {
    let default_doctor = (^($env.OX_DEFAULT | path join "bin/ox") doctor --json | from json)
    check-plugin-tools $default_doctor.checks

    let custom_doctor = (^($env.OX_CUSTOM | path join "bin/ox") doctor --json | from json)
    check-plugin-tools $custom_doctor.checks

    let packages = ($custom_doctor.checks | where name == "packages" | first)
    assert equal $packages.status "pass"
    assert (
      $packages.details
      | default []
      | any {|line| $line =~ '^bundled: custom-smoke(\s|$)' }
    )
  }
}
