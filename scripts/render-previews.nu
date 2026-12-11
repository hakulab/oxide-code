#!/usr/bin/env nu

# ==================================================================================================
# Regenerate deterministic Maple Mono NF lossless WebP previews, animated hero demo, and SHA-256
# manifests for `ox-tui`.
# ==================================================================================================

const SCRIPT_DIR = path self "."

def resolve-render-path [repo_root: path]: nothing -> list<string> {
  let required = ["resvg" "cwebp" "img2webp"]
  let missing = ($required | where { (which $in | is-empty) })

  if ($missing | is-empty) {
    $env.PATH
  } else {
    let tool_bins = (
      ^nix build "nixpkgs#resvg" "nixpkgs#libwebp"
        --inputs-from $repo_root
        --no-link
        --print-out-paths
      | lines
      | each { $in | path join "bin" }
    )
    $tool_bins | append $env.PATH
  }
}

def render-static-one [
  svg: path
  static_svg_dir: path
  static_png_dir: path
  font_dir: path
]: nothing -> nothing {
  let rel = ($svg | path relative-to $static_svg_dir)
  let stem = ($rel | str replace --regex '\.svg$' "")
  let png = ($static_png_dir | path join $"($stem).png")
  let webp = ("docs/assets" | path join $"($stem).webp")

  (
    ^resvg $svg $png
      --skip-system-fonts
      --use-fonts-dir $font_dir
      --monospace-family "Maple Mono NF"
      --zoom 2
  )

  (
    ^cwebp $png
      -lossless
      -z 9
      -quiet
      -o $webp
  )
}

def render-demo-one [
  svg: path
  demo_png_dir: path
  font_dir: path
]: nothing -> nothing {
  let base = ($svg | path parse | get stem)
  let png = ($demo_png_dir | path join $"($base).png")

  (
    ^resvg $svg $png
      --skip-system-fonts
      --use-fonts-dir $font_dir
      --monospace-family "Maple Mono NF"
      --zoom 4
  )
}

def render-with-tools [
  paths: record<
    static_svg_dir: path
    static_png_dir: path
    demo_svg_dir: path
    demo_png_dir: path
    font_dir: path
  >
]: nothing -> nothing {
  let static_svg_files = (
    glob ($paths.static_svg_dir | path join "**/*.svg")
    | sort
  )
  let _ = (
    $static_svg_files
    | par-each {|svg|
      render-static-one $svg $paths.static_svg_dir $paths.static_png_dir $paths.font_dir
    }
  )

  let demo_svg_files = (
    glob ($paths.demo_svg_dir | path join "frame_*.svg")
    | sort
  )
  let _ = (
    $demo_svg_files
    | par-each {|svg|
      render-demo-one $svg $paths.demo_png_dir $paths.font_dir
    }
  )

  let frame_args = (
    open --raw ($paths.demo_svg_dir | path join "manifest.txt")
    | lines
    | where { ($in | str trim | is-not-empty) }
    | each {|line|
      let parts = ($line | split row --regex '\s+')
      let base = ($parts.0 | path parse | get stem)
      let duration_ms = $parts.1
      ["-d" $duration_ms "-lossless" ($paths.demo_png_dir | path join $"($base).png")]
    }
    | flatten
  )

  (
    ^img2webp
      -loop 0
      ...$frame_args
      -o "docs/assets/demo/ox-demo.webp"
  )
}

# Regenerate static WebP previews, animated hero demo, and SHA-256 parity manifests.
def main []: nothing -> nothing {
  let repo_root = ($SCRIPT_DIR | path dirname)
  cd $repo_root

  let ox_tmp = ($env.TMPDIR? | default --empty "/tmp" | path join "ox")
  mkdir $ox_tmp
  let tmp_root = (mktemp --directory --tmpdir-path $ox_tmp "previews.XXXXXX")

  try {
    let static_svg_dir = ($tmp_root | path join "previews/svg")
    let static_png_dir = ($tmp_root | path join "previews/png")
    let demo_svg_dir = ($tmp_root | path join "demo/frames")
    let demo_png_dir = ($tmp_root | path join "demo/png")

    ^cargo build -p ox-plugin-statusline

    with-env {OX_PREVIEW_TMP_DIR: $tmp_root} {
      ^cargo run -p ox-tui-previews
    }

    let maple_out = (
      ^nix build "nixpkgs#maple-mono.NF"
        --inputs-from $repo_root
        --no-link
        --print-out-paths
      | str trim
    )
    let font_dir = ($maple_out | path join "share/fonts/truetype")

    for dir in [
      ($static_png_dir | path join "plugins")
      ($static_png_dir | path join "themes")
      ($static_png_dir | path join "tui")
      $demo_png_dir
      "docs/assets/plugins"
      "docs/assets/themes"
      "docs/assets/tui"
      "docs/assets/demo"
    ] {
      mkdir $dir
    }

    let render_path = (resolve-render-path $repo_root)
    with-env {PATH: $render_path} {
      render-with-tools {
        static_svg_dir: $static_svg_dir
        static_png_dir: $static_png_dir
        demo_svg_dir: $demo_svg_dir
        demo_png_dir: $demo_png_dir
        font_dir: $font_dir
      }
    }

    ^cp ($tmp_root | path join "previews.sha256") "crates/ox-tui-previews/tests/previews.sha256"
    ^cp ($tmp_root | path join "ox-demo.sha256") "crates/ox-tui-previews/tests/ox-demo.sha256"
  } finally {
    rm -rf $tmp_root
  }

  (
    ^cargo test
      -p ox-tui-previews
      --test tui_previews
  )
}
