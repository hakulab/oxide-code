#!/usr/bin/env bash
# cspell:ignore NPROCESSORS ONLN
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

tmp_root="$(mktemp -d "${TMPDIR:-/tmp}/ox-previews.XXXXXX")"
static_svg_dir="${tmp_root}/previews/svg"
static_png_dir="${tmp_root}/previews/png"
demo_svg_dir="${tmp_root}/demo/frames"
demo_png_dir="${tmp_root}/demo/png"

cleanup() {
  rm -rf "$tmp_root"
}
trap cleanup EXIT

OX_PREVIEW_TMP_DIR="$tmp_root" cargo run -p ox-tui --example render_previews

maple_out="$(nix build --no-link --print-out-paths nixpkgs#maple-mono.NF)"
font_dir="${maple_out}/share/fonts/truetype"

mkdir -p \
  "${static_png_dir}/themes" \
  "${static_png_dir}/tui" \
  "$demo_png_dir" \
  docs/assets/themes \
  docs/assets/tui \
  docs/assets/demo

render_static_one() {
  local svg="$1"
  local rel="${svg#"$STATIC_SVG_DIR"/}"
  local stem="${rel%.svg}"
  local png="${STATIC_PNG_DIR}/${stem}.png"
  local webp="docs/assets/${stem}.webp"
  resvg \
    --skip-system-fonts \
    --use-fonts-dir "$FONT_DIR" \
    --monospace-family "Maple Mono NF" \
    --zoom 2 \
    "$svg" \
    "$png"
  cwebp -lossless -z 9 -quiet "$png" -o "$webp"
}

render_demo_one() {
  local svg="$1"
  local base
  base="$(basename "$svg" .svg)"
  local png="${DEMO_PNG_DIR}/${base}.png"
  resvg \
    --skip-system-fonts \
    --use-fonts-dir "$FONT_DIR" \
    --monospace-family "Maple Mono NF" \
    --zoom 4 \
    "$svg" \
    "$png"
}

render_with_tools() {
  local jobs
  jobs="$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)"

  export FONT_DIR="$font_dir"
  export STATIC_SVG_DIR="$static_svg_dir"
  export STATIC_PNG_DIR="$static_png_dir"
  export DEMO_SVG_DIR="$demo_svg_dir"
  export DEMO_PNG_DIR="$demo_png_dir"
  export -f render_static_one render_demo_one

  # shellcheck disable=SC2016
  find "$static_svg_dir" -name '*.svg' -print0 \
    | sort -z \
    | xargs -0 -n 1 -P "$jobs" bash -euo pipefail -c 'render_static_one "$1"' _

  # shellcheck disable=SC2016
  find "$demo_svg_dir" -name 'frame_*.svg' -print0 \
    | sort -z \
    | xargs -0 -n 1 -P "$jobs" bash -euo pipefail -c 'render_demo_one "$1"' _

  local img2webp_args=(-loop 0)
  while read -r filename duration_ms; do
    [[ -n "$filename" ]] || continue
    local base="${filename%.svg}"
    img2webp_args+=(-d "$duration_ms" -lossless "${DEMO_PNG_DIR}/${base}.png")
  done <"${demo_svg_dir}/manifest.txt"

  img2webp "${img2webp_args[@]}" -o docs/assets/demo/ox-demo.webp
}

if command -v resvg >/dev/null 2>&1 \
  && command -v cwebp >/dev/null 2>&1 \
  && command -v img2webp >/dev/null 2>&1; then
  render_with_tools
else
  export -f render_static_one render_demo_one render_with_tools
  export font_dir static_svg_dir static_png_dir demo_svg_dir demo_png_dir
  nix shell nixpkgs#resvg nixpkgs#libwebp -c bash -euo pipefail -c render_with_tools
fi

cp "${tmp_root}/previews.sha256" docs/assets/previews.sha256
cp "${tmp_root}/ox-demo.sha256" docs/assets/demo/ox-demo.sha256

cargo test -p ox-tui --test tui_previews
