---
name: tui-previews
description: >-
  Design, regenerate, and visually inspect deterministic lossless WebP previews and animated hero
  demo for ox-tui themes and feature UIs. Use when changing TUI rendering, themes, or preview
  scenes.
---

# TUI Previews

Regenerate deterministic lossless `.webp` previews and the animated hero demo for `ox-tui` via `scripts/render-previews.nu`, verify SVG SHA-256 parity, and visually inspect the rendered assets before finishing a change.

## Outputs

- `docs/assets/plugins/*.webp`: plugin feature previews
- `docs/assets/themes/*.webp`: static theme previews
- `docs/assets/tui/*.webp`: static and animated TUI interaction previews
- `docs/assets/demo/ox-demo.mp4`: 4K-class (`3456×2392`, zoom 4) H.264 hero demo for the website and `README.md`
- `docs/assets/demo/ox-demo-poster.webp`: lossless 2x poster frame for the website `<video>` element
- `crates/ox-tui-previews/tests/previews.sha256`: static preview SVG checksums
- `crates/ox-tui-previews/tests/animated-previews.sha256`: animated preview frame SVG checksums

## Workflow

1. **Design the scene** in `crates/ox-tui-previews/src/preview_scenes.rs` (static theme and feature previews), `crates/ox-tui-previews/src/animated.rs` (animated TUI feature previews), or `crates/ox-tui-previews/src/demo_frames.rs` (animated hero demo). Keep every scene at the uniform `104`-column viewport width (`1728px` wide at 2x Retina zoom) using the built-in `nerd` glyph preset. Keep theme previews compact inside `104x28` while covering Markdown blocks, tool calls, the composer, and the statusline, and keep feature previews focused on a single interaction surface.

2. **Regenerate WebP previews, 4K hero MP4 with poster, and SHA-256 checksums**:

   ```bash
   ./scripts/render-previews.nu
   ```

   Pass `--only <stem>` (for example `demo/ox-demo`) to regenerate a single static or animated preview (including `ox-demo.mp4` and `ox-demo-poster.webp` for `demo/ox-demo`) and update only its entry in the corresponding `.sha256` manifest. Full SHA-256 parity verification still runs afterward, so shared rendering changes should use a full run.

   Always regenerate the `.webp`, `.mp4`, poster, and `.sha256` outputs together through this script (it writes the checksums only after every render succeeds), and never edit `.sha256` manifests alone.

3. **Visually inspect every changed `.webp` and `ox-demo.mp4` under `docs/assets/`** directly with `read_file` and check:

   - **Alignment and geometry**: borders, gutters, columns, and background fills line up cleanly across rows and edges.
   - **Spacing and rhythm**: adjacent blocks, labels, and chrome breathe cleanly without crowding or uneven gaps.
   - **Contrast, glyphs, and bounds**: text, badges, and Nerd Font glyphs are legible, properly proportioned, and free of clipping or overlap.
   - **Typography and numeric alignment**: wrapped notices, labels, and tables avoid a trailing orphan word on the last line, use consistent numeric units, and align value / percentage columns cleanly.

4. **Iterate until clean**. Adjust `ox-tui` rendering, `ox-tui-svg` geometry, or the preview scene, then repeat steps 2 and 3.

5. **Verify CI SHA-256 parity** (runs without Maple Mono NF installed):

   ```bash
   cargo test -p ox-tui-previews --test tui_previews
   ```

6. **Run a live `tmux` verification pass** when changing interactive rendering, overlays, composer modes, or keybindings. Launch the built `ox` binary in a detached `tmux` pane at `104x30`, drive keystrokes across the welcome screen, affected overlays, shell composer mode, keybindings, and quit with `tmux send-keys`, and inspect `tmux capture-pane` output alongside the rendered `.webp` previews (see [`docs/testing.md`][testing-tmux]).

7. **Refresh the `README.md` hero video** whenever `docs/assets/demo/ox-demo.mp4` changes by re-uploading the updated file to GitHub user-attachments and replacing the video URL in `README.md`.

[testing-tmux]: ../../../docs/testing.md#live-interactive-tui-verification-tmux
