---
title: Migrating from Pi / OMP
description: Move from Pi or Oh-My-Pi (OMP) to oxide-code with prompt override mappings, package_roots, and out-of-process plugin comparisons.
sidebar:
  order: 4
---

This guide covers switching from Pi (`earendil-works/pi`) or Oh-My-Pi (`can1357/oh-my-pi`, `OMP`) to `oxide-code` (`ox`). Both ecosystems value a minimal core and direct system-prompt control, while `ox` enforces a strict out-of-process boundary and a native Rust runtime.

## Why Switch

- **Native Rust runtime without Bun bloat**: `ox` ships as a `12.92 MiB` stripped binary (`5.62 ms` median `--version` startup, `13.72 MiB` idle PTY RSS on 2026-12-11), compared to `omp`'s `239.77 MiB` bundled Bun executable (`13.45 ms` startup). This eliminates Bun segfaults (`oh-my-pi#10118`), multi-GB RSS leaks (`oh-my-pi#19040`), and `600` to `800 MiB` baseline memory growth reported in Pi (`pi#7730`).
- **Process-isolated extensions**: Plugins run as standalone executables over stdio newline-delimited JSON-RPC 2.0 (`NDJSON`). A plugin bug cannot corrupt `ox`'s SQLite session store (`oh-my-pi#15586`), trigger `jiti` or ESM loader failures (`pi#7011`, `#12690`), or silently break prompt-cache state inside the host process (`pi#10956`).
- **Minimal core with official plugins included**: Core capabilities (`ox-plugin-tools`, `ox-plugin-mcp`, `ox-plugin-guard`, `ox-plugin-compaction`, `ox-plugin-stats`, `ox-plugin-statusline`) ship alongside `ox` as standalone executables outside `ox-core`. You get MCP, guard hooks, statuslines, and usage stats out of the box without bloating the core binary or assembling fragile third-party extension packs (`HN#49177124`).
- **Declarative prompt customization and `package_roots`**: `SystemPromptBuilder` supports per-section Markdown overrides under `.ox/prompts/` (with `{{default}}`, `{{cwd}}`, and `{{model}}` placeholders), and `package_roots` bundles reusable configs, skills, profiles, themes, and plugins in read-only directories.

## Honest Tradeoffs

- **No TypeScript extension runtime in `ox-core`**: Existing Pi / OMP TypeScript extensions do not run inside `ox-core`. An optional out-of-process compatibility bridge plugin is tracked in [#1460][Issue 1460].
- **No in-process host monkey-patching**: Pi and OMP allow extensions to patch internal host state directly in TypeScript. `ox` restricts plugins to the documented [`ox-protocol`][Plugin Protocol] requests and `host/*` callbacks.
- **Session branching UI**: `ox` supports SQLite `/fork`, `/rewind`, and non-destructive `/compact` epochs, while Pi's interactive `/tree` branch navigator provides a visual tree switcher that `ox` does not include.

## File and Concept Mapping

| Pi / OMP                       | `oxide-code` (`ox`)                                         | Notes                                                                               |
| ------------------------------ | ----------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| `AGENTS.md`                    | Layered `AGENTS.md`                                         | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`       |
| `SYSTEM.md` / prompt overrides | `.ox/prompts/<section>.md`                                  | Override `instructions`, `memory`, `skills`, or plugin sections with `{{default}}`  |
| Prompt templates               | `SKILL.md` with `user-invocable: true`                      | Invoked as `/<name> [args]` in the TUI                                              |
| Skills (`SKILL.md`)            | `.agents/skills/` or `.ox/skills/`                          | Supports `activation: always`, `on-demand`, `on-files`, and `on-tools`              |
| Packages                       | `package_roots` in `config.toml`                            | Read-only directories bundling configs, skills, profiles, themes, and plugins       |
| TypeScript extensions          | `[[plugins]]` over `ox-protocol` v1                         | Standalone executables in any language                                              |
| Custom UI / statusline         | [`ox-plugin-statusline`][Statusline Plugin] and [Plugin UI] | ANSI SGR statuslines and fullscreen interactive views with tabs and resize handling |
| `/tree` and `/fork`            | `/fork`, `/rewind`, and `ox sessions`                       | Non-destructive SQLite epochs with `--full` and `--epoch` inspection                |
| Multi-provider models          | `[providers]`, `[models]`, and `models.toml`                | Cross-provider `[profiles]` and subagent model resolution                           |

## Step-by-Step Migration

### 1. Port System Prompt Overrides

Keep your existing `AGENTS.md` files. If you customized `SYSTEM.md`, create `.ox/prompts/instructions.md` (trusted workspace) or `$XDG_CONFIG_HOME/ox/prompts/instructions.md` (see [System Prompt Sections]):

```markdown
{{default}}

Working directory: {{cwd}}. Keep edits focused and run tests before finishing.
```

An empty `<section>.md` file removes that built-in section cleanly.

### 2. Group Shared Configs with `package_roots`

If you distribute shared skills, profiles, themes, and plugins across machines, point `package_roots` in `$XDG_CONFIG_HOME/ox/config.toml` at your read-only package directories (see [Configuration]):

```toml
default_model = "claude"
package_roots = [
  "/path/to/my-ox-pack",
]

[providers.anthropic]
wire = "anthropic"
api_key_file = "/path/to/anthropic.key"

[models.claude]
provider = "anthropic"
model = "claude-sonnet-5-5"
```

### 3. Port Prompt Templates to `SKILL.md`

Move Pi prompt templates into `$XDG_CONFIG_HOME/ox/skills/<name>/SKILL.md` with `user-invocable: true` so they appear as `/<name>` slash commands (see [Skills]).

## For Extension Authors

Pi and OMP extensions run in-process inside Node or Bun via TypeScript loaders (`jiti` / ESM), which couples extension reliability to runtime versions, module resolution, and host internals.

In `ox`, extensions run as standalone executables over [`ox-protocol`][Plugin Protocol]:

- **Any language, zero loader friction**: Ship a compiled Rust or Go binary, a Python script, or a Node / Bun CLI. `ox` talks only over stdin and stdout NDJSON.
- **Built-in interactive UI protocol**: Emit ANSI SGR lines using the host-provided `RenderContext` (viewport size, glyph flags, and theme palette) for custom statuslines and fullscreen tabbed views (see [Plugin UI]).
- **Safe failure boundaries**: Per-request `timeout_ms`, `$/cancelRequest` cancellation, and piped stderr logging prevent a misbehaving plugin from freezing the TUI or corrupting session storage (see [Building Plugins]).

[Building Plugins]: ../building-plugins.md
[Configuration]: ../../reference/core/configuration.md
[Issue 1460]: https://github.com/hakulab/oxide-code/issues/1460
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Skills]: ../../reference/extensions/skills.md
[Statusline Plugin]: ../../../plugins/ox-plugin-statusline/README.md
[System Prompt Sections]: ../../reference/core/system-prompt.md
