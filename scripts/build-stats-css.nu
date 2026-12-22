#!/usr/bin/env nu

# ==================================================================================================
# Compile and format the checked-in Tailwind CSS v4 stylesheet for `ox-plugin-stats`.
# ==================================================================================================

const SCRIPT_DIR = path self "."
const INPUT_CSS = "plugins/ox-plugin-stats/assets/report.input.css"
const OUTPUT_CSS = "plugins/ox-plugin-stats/assets/report.css"
const PRETTIER_CONFIG = ".prettierrc.json"

def resolve-tool-path [repo_root: path]: nothing -> list<string> {
  let tools = [
    {
      bin: "tailwindcss"
      pkg: "nixpkgs#tailwindcss_4"
    }
    {
      bin: "prettier"
      pkg: "nixpkgs#prettier"
    }
  ]
  let missing_pkgs = (
    $tools
    | where { (which $in.bin | is-empty) }
    | get pkg
  )

  if ($missing_pkgs | is-empty) {
    $env.PATH
  } else {
    let tool_bins = (
      ^nix build ...$missing_pkgs
        --inputs-from $repo_root
        --no-link
        --print-out-paths
      | lines
      | each { $in | path join "bin" }
    )
    $tool_bins | append $env.PATH
  }
}

def compile-css [output: path]: nothing -> nothing {
  (
    ^tailwindcss
      -i $INPUT_CSS
      -o $output
      --optimize
  )
  (
    ^prettier
      --config $PRETTIER_CONFIG
      --write $output
  )
}

# Compile and format `plugins/ox-plugin-stats/assets/report.css`.
def main [
  --check # Fail if the checked-in stylesheet differs from freshly compiled output.
]: nothing -> nothing {
  let repo_root = ($SCRIPT_DIR | path dirname)
  cd $repo_root

  let tool_path = (resolve-tool-path $repo_root)

  if $check {
    let ox_tmp = ($env.TMPDIR? | default --empty "/tmp" | path join "ox")
    mkdir $ox_tmp
    let tmp_root = (mktemp --directory --tmpdir-path $ox_tmp "stats-css.XXXXXX")

    try {
      let tmp_css = ($tmp_root | path join "report.css")
      with-env {PATH: $tool_path} {
        compile-css $tmp_css
      }

      let generated = (open --raw $tmp_css)
      let checked_in = (open --raw $OUTPUT_CSS)
      if $generated != $checked_in {
        print --stderr $"($OUTPUT_CSS) is out of date. Run ./scripts/build-stats-css.nu to rebuild it."
        exit 1
      }
    } finally {
      rm -rf $tmp_root
    }
  } else {
    with-env {PATH: $tool_path} {
      compile-css $OUTPUT_CSS
    }
  }
}
