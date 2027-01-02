---
title: TUI Layer Model
description: Z-order rendering stack, above-input chrome composition, slot sizing rules, and overlay occlusion in ox-tui.
sidebar:
  order: 3
---

The interactive TUI combines an orthogonal 2D dock layout with a deterministic vertical z-order layer stack inside the primary canvas so dock panes, transient status indicators, queued steering messages, and floating panels compose without shifting the transcript or leaking mouse events. See [`ui.rs`][tui-ui], [`dock.rs`][tui-dock-render], [`app/dock.rs`][tui-dock-state], and [`chrome.rs`][tui-chrome] for the layout implementation and exact sizing constants.

## 2D Dock Layout

Before painting the primary conversation canvas, [`compute_dock_layout`][tui-dock-render] partitions the terminal frame around `primary` using fixed `left`, `right`, and `bottom` dock slots without nested split trees.

- **Outer horizontal split**: Side docks split horizontally first (`left | primary + bottom | right`) so `left` and `right` span the full terminal height and never form divider T-junctions. Each open dock slot renders a shared frame with clickable pane tabs, a close button, and a draggable 1-cell divider.
- **Responsive breakpoint demotion**: When terminal width falls below `[tui.layout].side_breakpoint` (clamped to the physical minimum required to keep `primary` and a side dock readable), active `left` or `right` panes project into the `bottom` dock as a pure layout transform without mutating saved slot assignments. Widening the terminal restores the original side placement automatically.
- **Short-terminal fallback**: When terminal height cannot fit `primary` above the bottom dock (whether on a narrow terminal with demoted side panes or a wide terminal with a bottom-docked pane, including the taller minimum readable height reserved for `PluginView`), a focused dock pane takes over the full frame via `narrow_fullscreen` while keeping the notice bar and statusline intact.
- **Composition with vertical layers**: The vertical z-order stack below runs inside `layout.primary`. Opening a modal overlay routes focus to the overlay layer and clears `narrow_fullscreen` so approval dialogs and pickers always render unobstructed. Whenever the `Agents` pane is visibly docked, the in-canvas background task strip suppresses itself to avoid duplicating active task rows.

## Z-Order Layer Stack

Layers paint from lowest to highest z-order. Higher layers overwrite lower layers visually and claim mouse hit regions first.

| Layer                                 | Placement                                                                   | Role                                                                                                                                   |
| ------------------------------------- | --------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| Transcript                            | Main vertical transcript slot                                               | Renders conversation history, tool cards, or the ephemeral welcome screen                                                              |
| Jump-to-bottom fallback               | Bottom-right corner of the transcript pane                                  | Renders the jump pill inside the transcript only when scrolled up and the bottom rail lacks space or the chrome zone is absent         |
| Breathing gap                         | Single blank row above the chrome zone                                      | Separates non-empty transcript content from above-input chrome in `"normal"` density when viewport height permits                      |
| Left flow                             | Top-down inside the above-input chrome zone                                 | Stacks the active turn activity indicator above queued user steering rows                                                              |
| Bottom-anchored rail                  | Final row of the above-input chrome zone, flush above the input box         | Holds the centered jump-to-bottom pill and the right-aligned status message resolved strictly as notice → action hint → contextual tip |
| Input and hints                       | Configured input slot and optional dedicated hints slot                     | Renders the composer, border badges, inline attachment tokens, and standalone wrapped tips when `"hints"` is listed in `layout.slots`  |
| Floating panels and completion popups | Anchored above the input box (or below when fewer than 3 rows remain above) | Renders inline overlays and trigger completion popups on top of all lower layers                                                       |

## Above-Input Chrome Invariants

The above-input chrome zone unifies the activity indicator, pending steering rows, the jump-to-bottom pill, and right-aligned status messages inside one vertical band directly above the input box.

- **Bottom-pinned rail**: Right-aligned status messages and the centered jump-to-bottom pill always sit on the bottom row of the above-input chrome zone, flush above the input box. Queued steering rows expand upward in the left flow and never push status messages or the jump pill away from the input box.
- **Bottom-row steering truncation**: When queued steering is visible and shares the bottom row with an inline right-aligned status message, only the final visible steering row (either the last visible queued item or the `+N more queued` overflow row) reserves horizontal space for the right message and truncates while preserving inline attachment chip styling. All upper steering rows use the full chrome rail width.
- **Jump pill centering and fallback**: When the transcript is scrolled up, the jump-to-bottom pill centers horizontally on the bottom rail and clamps between the end of any bottom left-flow content and the start of the right-aligned status message with spacing on both sides. If the bottom rail cannot fit the pill without colliding, it falls back to overlaying the bottom-right corner of the transcript pane.
- **Floating panel occlusion**: Inline overlays leave a 1-row breathing gap adjacent to the input box whenever vertical space allows. Before drawing the panel, the TUI clears both the panel bounds and that 1-row gap and registers a click-blocking overlay surface across the combined area so underlying transcript lines and bottom-rail controls never bleed through visually or receive mouse clicks through the gap. Completion popups anchor flush against the input box and clear their own bounds.

## Narrow-Viewport Rules

When the chrome rail is too narrow for left-flow content and a right-aligned status message to share the bottom row, placement follows message priority:

1. **Inline sharing**: If the activity indicator fits beside the right-aligned message with spacing, or if queued steering leaves enough room for a minimum steering slice beside the message, both share the bottom row inline.
2. **Dedicated notice footer**: When a notice cannot share the bottom row, it moves onto a dedicated bottom footer row below the activity indicator and pending steering. Pending steering shrinks by 1 row if needed so the minimum transcript height stays intact.
3. **Hint and tip suppression**: Contextual action hints and contextual tips never claim an extra row. When horizontal space is too tight to share the bottom row, they yield to the activity indicator and queued steering until width permits.

## Slot Sizing and Collapse Behavior

The main vertical layout mixes permanent placeholder geometry (which prevents transcript jitter) with dynamic slots that collapse to 0 rows when inactive.

| Slot                  | Idle Height           | Active Behavior                                                                                                                                |
| --------------------- | --------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| Above-input chrome    | Permanent 1-row floor | Reserves at least 1 row when idle and expands vertically for queued steering (up to 8 rows) and stacked notices within the row budget          |
| Breathing gap         | Collapses to 0 rows   | Renders 1 blank row above the chrome zone in `"normal"` density when the transcript slot is configured, non-empty, and viewport height permits |
| Session breadcrumb    | Collapses to 0 rows   | Renders 1 row when focused on a subagent or attached session, or on the root session when `"header"` is omitted and permissions are pending    |
| Background task strip | Collapses to 0 rows   | Renders directly below the input box while background tasks exist, up to `[tui.tasks].max_visible` rows within remaining viewport height       |
| Statusline gap        | Collapses to 0 rows   | Renders 1 blank row between the background task strip and the statusline when both are visible and viewport height permits                     |
| Dedicated hints       | Collapses to 0 rows   | Renders 1 or 2 wrapped rows for active tips when `"hints"` is listed in `[tui.layout].slots`, removing tips from the bottom rail               |

The transcript slot always keeps a 3-row minimum height before dynamic chrome slots expand into the remaining viewport budget.

## Related Documentation

- [TUI Reference]: declarative `[tui]` configuration, presets, notices, and overlays.
- [Mid-Stream Steering]: queued and interrupt steering controls, recall, and terminal-aware send-now hints.
- [Architecture Overview]: workspace crate layout and dependency boundaries.

[Architecture Overview]: overview.md
[Mid-Stream Steering]: ../reference/core/steering.md
[TUI Reference]: ../reference/tui/tui.md
[tui-chrome]: ../../crates/ox-tui/src/render/ui/chrome.rs
[tui-dock-render]: ../../crates/ox-tui/src/render/ui/dock.rs
[tui-dock-state]: ../../crates/ox-tui/src/app/dock.rs
[tui-ui]: ../../crates/ox-tui/src/render/ui.rs
