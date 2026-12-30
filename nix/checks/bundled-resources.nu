# ==================================================================================================
# Bundled Resource Packages Check
# ==================================================================================================

use std/assert

# Verify packaged ox discovers bundled default and essentials resource packages and their skills.
def main []: nothing -> nothing {
  let orig_cwd = $env.PWD
  let tmp_dir = (mktemp --directory)

  try {
    let dirs = {
      home: ($tmp_dir | path join "home")
      cfg: ($tmp_dir | path join "cfg")
      data: ($tmp_dir | path join "data")
      state: ($tmp_dir | path join "state")
      cache: ($tmp_dir | path join "cache")
      work: ($tmp_dir | path join "work")
    }
    (
      $dirs
      | values
      | each {|dir| mkdir $dir }
    )

    hide-env --ignore-errors OX_CONFIG XDG_DATA_DIRS
    cd $dirs.work

    let doctor = (
      with-env {
        HOME: $dirs.home
        XDG_CONFIG_HOME: $dirs.cfg
        XDG_DATA_HOME: $dirs.data
        XDG_STATE_HOME: $dirs.state
        XDG_CACHE_HOME: $dirs.cache
      } {
        ^$env.OX_BIN doctor --json
        | from json
      }
    )

    let packages = (
      $doctor.checks
      | where name == "packages"
      | first
    )
    assert equal $packages.status "pass"
    assert (
      $packages.details?
      | default []
      | any {|line| $line =~ '^bundled: default(\s|$)' }
    )
    assert (
      $packages.details?
      | default []
      | any {|line| $line =~ '^bundled: essentials(\s|$)' }
    )

    let skills = (
      $doctor.checks
      | where name == "skills"
      | first
    )
    assert equal $skills.status "pass"
    assert equal ($skills.details? | default []) []

    let count = (
      $skills.summary
      | parse --regex '^(?<n>\d+) skill\(s\) discovered$'
      | first
      | get n
      | into int
    )
    assert ($count >= 2)
  } finally {
    cd $orig_cwd
    rm -rf $tmp_dir
  }
}
