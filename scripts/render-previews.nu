#!/usr/bin/env nu

# ==================================================================================================
# Regenerate deterministic Maple Mono NF lossless static and animated WebP previews and SHA-256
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

def render-svg [
  svg: path
  png: path
  font_dir: path
  zoom: string
]: nothing -> nothing {
  (
    ^resvg $svg $png
      --skip-system-fonts
      --use-fonts-dir $font_dir
      --monospace-family "Maple Mono NF"
      --zoom $zoom
  )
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
  mkdir ($png | path dirname)
  mkdir ($webp | path dirname)

  render-svg $svg $png $font_dir "2"

  (
    ^cwebp $png
      -lossless
      -z 9
      -quiet
      -o $webp
  )
}

def render-animated-frame [
  svg: path
  png_dir: path
  font_dir: path
  zoom: string
]: nothing -> nothing {
  let base = ($svg | path parse | get stem)
  let png = ($png_dir | path join $"($base).png")

  render-svg $svg $png $font_dir $zoom
}

def render-animated-one [
  rel_stem: string
  zoom: string
  animated_svg_dir: path
  animated_png_dir: path
  font_dir: path
]: nothing -> nothing {
  let svg_dir = ($animated_svg_dir | path join $rel_stem)
  let png_dir = ($animated_png_dir | path join $rel_stem)
  let webp = ("docs/assets" | path join $"($rel_stem).webp")
  mkdir $png_dir
  mkdir ($webp | path dirname)

  let svg_files = (
    glob ($svg_dir | path join "frame_*.svg")
    | sort
  )
  (
    $svg_files
    | par-each {|svg|
      render-animated-frame $svg $png_dir $font_dir $zoom
    }
    | ignore
  )

  let frame_args = (
    open --raw ($svg_dir | path join "manifest.txt")
    | lines
    | where { ($in | str trim | is-not-empty) }
    | each {|line|
      let parts = ($line | split row --regex '\s+')
      let base = ($parts.0 | path parse | get stem)
      let duration_ms = $parts.1
      ["-d" $duration_ms "-lossless" ($png_dir | path join $"($base).png")]
    }
    | flatten
  )

  (
    ^img2webp
      -loop 0
      ...$frame_args
      -o $webp
  )
}

def render-with-tools [
  paths: record<
    static_svg_dir: path
    static_png_dir: path
    animated_dir: path
    animated_png_dir: path
    font_dir: path
  >
]: nothing -> nothing {
  let static_svg_files = (
    glob ($paths.static_svg_dir | path join "**/*.svg")
    | sort
  )
  (
    $static_svg_files
    | par-each {|svg|
      render-static-one $svg $paths.static_svg_dir $paths.static_png_dir $paths.font_dir
    }
    | ignore
  )

  let animated_svg_dir = ($paths.animated_dir | path join "svg")
  let animated_entries = (
    open --raw ($paths.animated_dir | path join "index.txt")
    | lines
    | where { ($in | str trim | is-not-empty) }
    | each {|line|
      let parts = ($line | split row --regex '\s+')
      {
        rel_stem: $parts.0
        zoom: $parts.1
      }
    }
  )

  for entry in $animated_entries {
    (
      render-animated-one
        $entry.rel_stem
        $entry.zoom
        $animated_svg_dir
        $paths.animated_png_dir
        $paths.font_dir
    )
  }
}

def parse-sha256-lines [path: path]: nothing -> table<path: string, line: string> {
  if not ($path | path exists) {
    return []
  }

  open --raw $path
  | lines
  | where { ($in | str trim | is-not-empty) }
  | each {|line|
    let parts = ($line | split row --number 2 "  ")
    {
      path: $parts.1
      line: $line
    }
  }
}

def merge-sha256-manifest [
  generated: path
  target: path
]: nothing -> nothing {
  let incoming = (parse-sha256-lines $generated)
  if ($incoming | is-empty) {
    return
  }

  let incoming_paths = ($incoming | get path)
  let kept = (
    parse-sha256-lines $target
    | where { $in.path not-in $incoming_paths }
  )
  let merged = (
    $kept
    | append $incoming
    | sort-by path
    | get line
    | str join "\n"
  )
  $"($merged)\n" | save --force $target
}

# Regenerate static and animated WebP previews and SHA-256 parity manifests.
def main [
  --only: string # Regenerate one preview by stem (e.g. `demo/ox-demo` or `tui/command-palette`).
]: nothing -> nothing {
  let repo_root = ($SCRIPT_DIR | path dirname)
  cd $repo_root

  let ox_tmp = ($env.TMPDIR? | default --empty "/tmp" | path join "ox")
  mkdir $ox_tmp
  let tmp_root = (mktemp --directory --tmpdir-path $ox_tmp "previews.XXXXXX")

  try {
    let static_svg_dir = ($tmp_root | path join "previews/svg")
    let static_png_dir = ($tmp_root | path join "previews/png")
    let animated_dir = ($tmp_root | path join "animated")
    let animated_png_dir = ($tmp_root | path join "animated/png")

    let export_args = if $only != null {
      ["--" "--only" $only]
    } else {
      []
    }
    with-env {OX_PREVIEW_TMP_DIR: $tmp_root} {
      ^cargo run -p ox-tui-previews ...$export_args
    }

    let maple_out = (
      ^nix build "nixpkgs#maple-mono.NF"
        --inputs-from $repo_root
        --no-link
        --print-out-paths
      | str trim
    )
    let font_dir = ($maple_out | path join "share/fonts/truetype")

    let render_path = (resolve-render-path $repo_root)
    with-env {PATH: $render_path} {
      render-with-tools {
        static_svg_dir: $static_svg_dir
        static_png_dir: $static_png_dir
        animated_dir: $animated_dir
        animated_png_dir: $animated_png_dir
        font_dir: $font_dir
      }
    }

    let generated_static_sha = ($tmp_root | path join "previews.sha256")
    let generated_animated_sha = ($tmp_root | path join "animated-previews.sha256")
    if $only != null {
      merge-sha256-manifest $generated_static_sha "crates/ox-tui-previews/tests/previews.sha256"
      (
        merge-sha256-manifest
          $generated_animated_sha
          "crates/ox-tui-previews/tests/animated-previews.sha256"
      )
    } else {
      ^cp $generated_static_sha "crates/ox-tui-previews/tests/previews.sha256"
      ^cp $generated_animated_sha "crates/ox-tui-previews/tests/animated-previews.sha256"
    }
  } finally {
    rm -rf $tmp_root
  }

  (
    ^cargo test
      -p ox-tui-previews
      --test tui_previews
  )
}
