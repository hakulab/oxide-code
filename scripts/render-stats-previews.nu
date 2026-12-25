#!/usr/bin/env nu

# Regenerate deterministic light and dark WebP previews for `/stats report` HTML analytics reports.

use std-rfc/str

use ./lib/nix-tools.nu [make-ox-tmpdir nix-out-path resolve-nix-path]

const SCRIPT_DIR = path self "."
const PREVIEW_HELPER = "lib/render-html-preview.py"
const LIGHT_WEBP = "docs/assets/plugins/stats-report-light.webp"
const DARK_WEBP = "docs/assets/plugins/stats-report-dark.webp"

def write-fontconfig [
  sarasa_out: path
  maple_out: path
  tmp_root: path
]: nothing -> path {
  let fonts_conf = ($tmp_root | path join "fonts.conf")
  let cache_dir = ($tmp_root | path join "fc-cache")
  let sarasa_fonts = ($sarasa_out | path join "share/fonts")
  let maple_fonts = ($maple_out | path join "share/fonts")
  let xml = (
    $'
    <?xml version="1.0"?>
    <!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
    <fontconfig>
      <dir>($sarasa_fonts)</dir>
      <dir>($maple_fonts)</dir>
      <cachedir>($cache_dir)</cachedir>
    </fontconfig>
    '
    | str dedent
  )
  $xml | save --force $fonts_conf
  $fonts_conf
}

def has-playwright []: nothing -> bool {
  if (which "python3" | is-empty) {
    return false
  }
  let check = (^python3 -c "import playwright" | complete)
  $check.exit_code == 0
}

def render-screenshots [
  html_path: path
  light_png: path
  dark_png: path
  fonts_conf: path
]: nothing -> nothing {
  if not (has-playwright) {
    error make {
      msg: "python3 with playwright and Chromium is required. Run inside a browser dev shell or virtual environment with playwright installed."
    }
  }
  let helper = ($SCRIPT_DIR | path join $PREVIEW_HELPER)
  with-env {FONTCONFIG_FILE: $fonts_conf} {
    ^python3 $helper $html_path $light_png $dark_png
  }
}

def encode-webp [
  png: path
  webp: path
]: nothing -> nothing {
  mkdir ($webp | path dirname)
  (
    ^cwebp $png
      -q 90
      -m 6
      -quiet
      -o $webp
  )
}

# Regenerate deterministic light and dark WebP previews for `/stats report`.
def main []: nothing -> nothing {
  if $nu.os-info.name != "linux" {
    error make {
      msg: $"render-stats-previews.nu requires Linux for Fontconfig-pinned Chromium rendering \(current OS: ($nu.os-info.name)\)."
    }
  }

  let repo_root = ($SCRIPT_DIR | path dirname)
  cd $repo_root

  let tmp_root = (make-ox-tmpdir "stats-previews")

  try {
    let html_path = ($tmp_root | path join "report.html")
    let light_png = ($tmp_root | path join "stats-report-light.png")
    let dark_png = ($tmp_root | path join "stats-report-dark.png")

    (
      ^cargo run
        -p ox-plugin-stats
        --example render_preview_html
        -- $html_path
    )

    let sarasa_out = (nix-out-path $repo_root "nixpkgs#sarasa-gothic")
    let maple_out = (nix-out-path $repo_root "nixpkgs#maple-mono.NF")
    let fonts_conf = (write-fontconfig $sarasa_out $maple_out $tmp_root)

    render-screenshots $html_path $light_png $dark_png $fonts_conf

    let render_path = (
      resolve-nix-path $repo_root [
        [cmd pkg];
        ["cwebp" "nixpkgs#libwebp"]
      ]
    )
    with-env {PATH: $render_path} {
      encode-webp $light_png $LIGHT_WEBP
      encode-webp $dark_png $DARK_WEBP
    }
  } finally {
    rm -rf $tmp_root
  }
}
