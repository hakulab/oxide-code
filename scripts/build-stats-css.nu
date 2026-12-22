#!/usr/bin/env nu

# Compile and format the checked-in Tailwind CSS v4 stylesheet for `ox-plugin-stats`.

use ./lib/nix-tools.nu [make-ox-tmpdir resolve-nix-path]

const SCRIPT_DIR = path self "."
const INPUT_CSS = "plugins/ox-plugin-stats/assets/report.input.css"
const OUTPUT_CSS = "plugins/ox-plugin-stats/assets/report.css"
const PRETTIER_CONFIG = ".prettierrc.json"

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

  let tool_path = (
    resolve-nix-path $repo_root [
      [cmd pkg];
      ["tailwindcss" "nixpkgs#tailwindcss_4"]
      ["prettier" "nixpkgs#prettier"]
    ]
  )

  if $check {
    let tmp_root = (make-ox-tmpdir "stats-css")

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
