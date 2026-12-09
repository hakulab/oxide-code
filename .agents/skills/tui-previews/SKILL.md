---
name: tui-previews
description: Design, regenerate, and visually inspect deterministic lossless WebP previews and animated hero demo for ox-tui themes and feature UIs. Use when changing TUI rendering, themes, or preview scenes.
---

# TUI Previews

Generate deterministic Maple Mono NF lossless `.webp` snapshots of `ox-tui` through the unified `Buffer` -> `ox-tui-svg` -> `resvg --zoom 2` -> `cwebp -lossless` / `img2webp -lossless` pipeline, verify intermediate-SVG SHA-256 parity, and visually inspect the rendered `.webp` files before finishing a change.

## Workflow

1. **Design the scene** in `crates/ox-tui/tests/common/preview_scenes.rs` (static theme and feature previews) or `crates/ox-tui/tests/common/demo_frames.rs` (animated `ox-demo.webp`). Keep every scene at the uniform `104`-column viewport width (`1728px` wide at 2x Retina zoom) using the built-in `nerd` glyph preset. Keep theme previews compact inside `104x28` while exercising headings, lists, inline code, links, fenced code blocks, tables, tool calls, input, and the statusline, and keep feature previews focused on a single interaction surface.

2. **Regenerate all WebP previews and SHA-256 checksums** (`docs/assets/plugins/*.webp`, `docs/assets/themes/*.webp`, `docs/assets/tui/*.webp`, `docs/assets/demo/ox-demo.webp`, `crates/ox-tui/tests/previews.sha256`, and `crates/ox-tui/tests/ox-demo.sha256`):

   ```bash
   ./scripts/render-previews.nu
   ```

   This exports intermediate SVGs with `cargo run -p ox-tui --example render_previews`, rasterizes them at 2x zoom with `resvg` using `nixpkgs#maple-mono.NF` (`--skip-system-fonts --monospace-family "Maple Mono NF"`), encodes lossless `.webp` assets via `cwebp -lossless` / `img2webp -lossless`, and writes the matching SHA-256 manifests only after every `.webp` succeeds. Always regenerate the `.webp` previews, `ox-demo.webp`, and both `.sha256` files together via `./scripts/render-previews.nu`, and never update `.sha256` manifests alone.

3. **Visually inspect the rendered `.webp` images** directly with `read_file` (for example `docs/assets/themes/catppuccin-mocha.webp`, `docs/assets/themes/catppuccin-latte.webp`, `docs/assets/tui/resume-picker.webp`, `docs/assets/tui/rewind-picker.webp`, `docs/assets/tui/permission-confirm.webp`, `docs/assets/plugins/statusline-styles.webp`) and check:

   - Table borders and vertical gutters are straight, continuous, and pixel-aligned.
   - Code block gutters align cleanly with the language label and highlighted code lines.
   - Blank lines separate adjacent Markdown blocks so nothing crowds the line above it.
   - The prompt (`❯`) aligns with the left edge of the transcript.
   - Inline code pills, links, overlays, Nerd Font icons, context progress slice, and statusline pill / powerline caps have readable contrast, exact background alignment, and no clipping.

4. **Iterate until clean**. Adjust `ox-tui` rendering, `ox-tui-svg` geometry, or the preview scene, then repeat steps 2 and 3.

5. **Verify CI SHA-256 parity** (runs without Maple Mono NF installed):

   ```bash
   cargo test -p ox-tui --test tui_previews
   ```
