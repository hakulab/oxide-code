---
name: tui-previews
description: Design, regenerate, and visually inspect deterministic SVG previews for ox-tui themes. Use when changing TUI rendering, themes, or preview scenes.
---

# TUI Previews

Generate deterministic SVG snapshots of `ox-tui` using `ox-tui-svg` and visually inspect the rendered PNGs before finishing a change.

## Workflow

1. **Design the scene** in `crates/ox-tui/tests/theme_previews.rs` (`build_preview_app`). Keep the transcript compact enough to fit inside the fixed `88x28` test viewport while exercising headings, lists, inline code, links, fenced code blocks, tables, tool calls, input, and the statusline.
2. **Regenerate the SVGs** for all built-in themes under `docs/assets/themes/`:

   ```bash
   UPDATE_THEME_PREVIEWS=1 cargo test -p ox-tui --test theme_previews
   ```

3. **Rasterize to PNG and inspect** with ImageMagick (`magick`) and `read_file`:

   ```bash
   magick -density 192 docs/assets/themes/material-dark.svg /tmp/ox-preview-material-dark.png
   ```

   Open the PNG with `read_file` and check:
   - Table borders and vertical gutters are straight, continuous, and pixel-aligned.
   - Code block gutters align cleanly with the language label and highlighted code lines.
   - Blank lines separate adjacent Markdown blocks so nothing crowds the line above it.
   - The prompt (`❯`) aligns with the left edge of the transcript.
   - Inline code pills, links, and statusline segments have readable contrast and no clipping.

4. **Iterate until clean**. Adjust `ox-tui` rendering, `ox-tui-svg` geometry, or the preview scene, then repeat steps 2 and 3.
5. **Verify snapshot parity** without `UPDATE_THEME_PREVIEWS`:

   ```bash
   cargo test -p ox-tui --test theme_previews
   ```
