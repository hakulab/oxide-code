# ==================================================================================================
# Wrapped ox Layout Check
# ==================================================================================================

use std/assert

# --------------------------------------------------------------------------------------------------
# Helpers
# --------------------------------------------------------------------------------------------------

def check-bin-only-ox [pkg_dir: path]: nothing -> nothing {
  let entries = (
    ls --all --short-names ($pkg_dir | path join "bin")
    | get name
  )
  assert equal $entries ["ox"]
}

def check-plugin-tools [checks: table]: nothing -> nothing {
  let check = (
    $checks
    | where name == "plugin:tools"
    | first
  )
  assert equal $check.status "pass"
  assert (
    $check.details
    | default []
    | any {|line| $line =~ '^command: /nix/store/.*/bin/ox-plugin-tools$' }
  )
}

# --------------------------------------------------------------------------------------------------
# Entry point
# --------------------------------------------------------------------------------------------------

# Verify wrapped ox bin isolation, extraWrapperArgs execution, plugin resolution, and custom packages.
def main []: nothing -> nothing {
  check-bin-only-ox $env.OX_DEFAULT
  check-bin-only-ox $env.OX_CUSTOM

  let marker = ($env.TMPDIR | path join "marker")
  let version = (
    with-env {OX_WRAPPER_MARKER: $marker} {
      ^($env.OX_CUSTOM | path join "bin/ox") --version
      | complete
    }
  )
  assert equal $version.exit_code 0 $version.stderr

  let marker_text = (
    open --raw $marker
    | into string
  )
  assert equal $marker_text "ok"

  let home = ($env.TMPDIR | path join "home")
  mkdir $home

  with-env {HOME: $home} {
    let default_doctor = (
      ^($env.OX_DEFAULT | path join "bin/ox") doctor --json
      | from json
    )
    check-plugin-tools $default_doctor.checks

    let custom_doctor = (
      ^($env.OX_CUSTOM | path join "bin/ox") doctor --json
      | from json
    )
    check-plugin-tools $custom_doctor.checks

    let packages = (
      $custom_doctor.checks
      | where name == "packages"
      | first
    )
    assert equal $packages.status "pass"
    assert (
      $packages.details
      | default []
      | any {|line| $line =~ '^bundled: custom-smoke(\s|$)' }
    )
  }
}
