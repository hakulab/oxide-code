---
name: tui-previews
description: Design, regenerate, and visually inspect deterministic SVG previews for ox-tui themes and feature UIs. Use when changing TUI rendering, themes, or preview scenes.
---

# TUI Previews

Generate deterministic SVG snapshots of `ox-tui` using `ox-tui-svg` and visually inspect the rendered PNGs before finishing a change.

## Workflow

1. **Design the scene** in `crates/ox-tui/tests/tui_previews.rs`. Keep theme previews compact enough to fit inside the fixed `88x28` test viewport while exercising headings, lists, inline code, links, fenced code blocks, tables, tool calls, input, and the statusline, and keep feature previews focused on a single interaction surface.

2. **Regenerate the SVGs** for all built-in themes under `docs/assets/themes/` and feature UIs under `docs/assets/tui/`:

   ```bash
   OX_UPDATE_TUI_PREVIEWS=1 cargo test -p ox-tui --test tui_previews
   ```

3. **Rasterize to PNG and inspect** with ImageMagick (`magick`) and `read_file`:

   ```bash
   mkdir -p /tmp/ox/previews && magick -density 192 docs/assets/themes/catppuccin-mocha.svg /tmp/ox/previews/catppuccin-mocha.png
   ```

   Open the PNG with `read_file` and check:

   - Table borders and vertical gutters are straight, continuous, and pixel-aligned.
   - Code block gutters align cleanly with the language label and highlighted code lines.
   - Blank lines separate adjacent Markdown blocks so nothing crowds the line above it.
   - The prompt (`❯`) aligns with the left edge of the transcript.
   - Inline code pills, links, overlays, and statusline segments have readable contrast, exact background alignment, and no clipping.

4. **Iterate until clean**. Adjust `ox-tui` rendering, `ox-tui-svg` geometry, or the preview scene, then repeat steps 2 and 3.

5. **Verify snapshot parity** without `OX_UPDATE_TUI_PREVIEWS`:

   ```bash
   cargo test -p ox-tui --test tui_previews
   ```
