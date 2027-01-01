#!/usr/bin/env nu

# Regenerate deterministic Maple Mono NF lossless WebP previews and the 4K MP4 hero demo with
# poster for `ox-tui`.

use ./lib/nix-tools.nu [make-ox-tmpdir nix-out-path resolve-nix-path]

const SCRIPT_DIR = path self "."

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

def encode-lossless-webp [
  png: path
  webp: path
]: nothing -> nothing {
  (
    ^cwebp $png
      -lossless
      -z 9
      -quiet
      -o $webp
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
  encode-lossless-webp $png $webp
}

def rasterize-frames [
  svg_files: list<path>
  png_dir: path
  font_dir: path
  zoom: string
]: nothing -> nothing {
  mkdir $png_dir
  (
    $svg_files
    | par-each {|svg|
      let base = ($svg | path parse | get stem)
      render-svg $svg ($png_dir | path join $"($base).png") $font_dir $zoom
    }
    | ignore
  )
}

def encode-animated-webp [
  frames: table<base: string, duration_ms: string>
  png_dir: path
  webp: path
]: nothing -> nothing {
  let frame_args = (
    $frames
    | each {|f| ["-d" $f.duration_ms "-lossless" ($png_dir | path join $"($f.base).png")] }
    | flatten
  )
  (
    ^img2webp
      -loop 0
      ...$frame_args
      -o $webp
  )
}

def encode-demo-mp4 [
  frames: table<base: string, duration_ms: string>
  png_dir: path
  mp4: path
]: nothing -> nothing {
  let concat_lines = (
    $frames
    | each {|f|
      let secs = (($f.duration_ms | into float) / 1000)
      [$"file '($f.base).png'" $"duration ($secs)"]
    }
    | flatten
  )
  let total_secs = (
    (
      $frames
      | each { $in.duration_ms | into float }
      | append 0.0
      | math sum
    ) / 1000
  )
  let last_file = $"($frames | last | get base).png"
  let concat_file = ($png_dir | path join "concat.txt")
  let concat_body = (
    ["ffconcat version 1.0"]
    | append $concat_lines
    | append [$"file '($last_file)'"]
    | str join "\n"
  )
  $"($concat_body)\n" | save --force $concat_file

  (
    ^ffmpeg
      -y
      -f concat
      -i $concat_file
      -vf "fps=25"
      -t $"($total_secs)"
      -c:v libx264
      -preset slow
      -crf 20
      -tune stillimage
      -pix_fmt yuv420p
      -g 250
      -threads 4
      -x264-params "threads=4:lookahead-threads=1"
      -flags:v +bitexact
      -movflags +faststart
      -map_metadata -1
      -fflags +bitexact
      $mp4
  )
}

def render-animated-one [
  entry: record<rel_stem: string, zoom: string>
  animated_svg_dir: path
  animated_png_dir: path
  font_dir: path
]: nothing -> nothing {
  let svg_dir = ($animated_svg_dir | path join $entry.rel_stem)
  let png_dir = ($animated_png_dir | path join $entry.rel_stem)
  let webp = ("docs/assets" | path join $"($entry.rel_stem).webp")
  mkdir ($webp | path dirname)

  let svg_files = (glob ($svg_dir | path join "frame_*.svg") | sort)
  let manifest_lines = (
    open --raw ($svg_dir | path join "manifest.txt")
    | lines
    | where { $in | str trim | is-not-empty }
  )
  let frames = (
    $manifest_lines
    | where { not ($in | str starts-with "#") }
    | each {|line|
      let parts = ($line | split row --regex '\s+')
      {
        base: ($parts.0 | path parse | get stem)
        duration_ms: $parts.1
      }
    }
  )

  rasterize-frames $svg_files $png_dir $font_dir $entry.zoom

  if $entry.rel_stem == "demo/ox-demo" {
    encode-demo-mp4 $frames $png_dir ("docs/assets" | path join $"($entry.rel_stem).mp4")

    let poster_line = (
      $manifest_lines
      | where { $in | str starts-with "# poster:" }
      | get --optional 0
    )
    if $poster_line == null {
      error make {msg: $"missing `# poster:` entry in ($svg_dir)/manifest.txt"}
    }
    let poster_base = (
      $poster_line
      | str replace "# poster:" ""
      | str trim
      | path parse
      | get stem
    )
    let poster_png = ($png_dir | path join $"($poster_base)-2x.png")
    let poster_webp = ("docs/assets" | path join $"($entry.rel_stem)-poster.webp")
    render-svg ($svg_dir | path join $"($poster_base).svg") $poster_png $font_dir "2"
    encode-lossless-webp $poster_png $poster_webp
  } else {
    encode-animated-webp $frames $png_dir $webp
  }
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
  let static_svg_files = (glob ($paths.static_svg_dir | path join "**/*.svg") | sort)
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
    | where { $in | str trim | is-not-empty }
    | each {|line|
      let parts = ($line | split row --regex '\s+')
      {
        rel_stem: $parts.0
        zoom: $parts.1
      }
    }
  )

  for entry in $animated_entries {
    render-animated-one $entry $animated_svg_dir $paths.animated_png_dir $paths.font_dir
  }
}

def parse-sha256-lines [path: path]: nothing -> table<path: string, line: string> {
  if not ($path | path exists) {
    return []
  }

  open --raw $path
  | lines
  | where { $in | str trim | is-not-empty }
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
  let kept = (parse-sha256-lines $target | where { $in.path not-in $incoming_paths })
  let merged = (
    $kept
    | append $incoming
    | sort-by path
    | get line
    | str join "\n"
  )
  $"($merged)\n" | save --force $target
}

# Regenerate static and animated WebP previews, the 4K MP4 hero demo with poster, and SHA-256
# parity manifests.
def main [
  --only: string # Regenerate one preview by stem (e.g. `demo/ox-demo` or `tui/command-palette`).
]: nothing -> nothing {
  let repo_root = ($SCRIPT_DIR | path dirname)
  cd $repo_root

  let tmp_root = (make-ox-tmpdir "previews")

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

    let maple_out = (nix-out-path $repo_root "nixpkgs#maple-mono.NF")
    let font_dir = ($maple_out | path join "share/fonts/truetype")

    let render_path = (
      resolve-nix-path $repo_root [
        "nixpkgs#resvg"
        "nixpkgs#libwebp"
        "nixpkgs#ffmpeg-headless"
      ]
    )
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
    let static_sha = "crates/ox-tui-previews/tests/previews.sha256"
    let animated_sha = "crates/ox-tui-previews/tests/animated-previews.sha256"
    if $only != null {
      merge-sha256-manifest $generated_static_sha $static_sha
      merge-sha256-manifest $generated_animated_sha $animated_sha
    } else {
      ^cp $generated_static_sha $static_sha
      ^cp $generated_animated_sha $animated_sha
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
