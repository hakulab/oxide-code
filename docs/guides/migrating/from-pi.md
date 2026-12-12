---
title: Migrating from Pi / OMP
description: Move from Pi or Oh-My-Pi (OMP) to oxide-code with prompt override mappings, package_roots, and out-of-process plugin comparisons.
sidebar:
  order: 4
---

This guide covers switching from Pi (`earendil-works/pi`) or Oh-My-Pi (`can1357/oh-my-pi`, `OMP`) to `oxide-code` (`ox`). Both ecosystems value a minimal core and direct system-prompt control, while `ox` enforces a strict out-of-process boundary and a native Rust runtime.

## Why Switch

- **Native Rust runtime without Bun bloat**: `ox` ships as a compact stripped Rust binary with fast startup and low idle memory usage (see [Performance]).

  - Avoids [Bun segfaults][oh-my-pi-10118], [multi-GB RSS leaks][oh-my-pi-19040] in OMP, and [baseline memory growth][pi-7730] reported in Pi.

- **Process-isolated extensions**: Plugins run as standalone executables over stdio newline-delimited JSON-RPC 2.0 (`NDJSON`).

  - A plugin bug cannot [corrupt `ox`'s SQLite session store][oh-my-pi-15586] or [silently break prompt-cache state][pi-10956] inside the host process.
  - Standalone executables avoid [`jiti` and ESM loader failures][pi-7011] across runtime upgrades.

- **Minimal core with official plugins included**: Core capabilities (`ox-plugin-tools`, `ox-plugin-mcp`, `ox-plugin-guard`, `ox-plugin-compaction`, `ox-plugin-stats`, `ox-plugin-statusline`) ship alongside `ox` as standalone executables outside `ox-core`.

  - You get MCP, guard hooks, statuslines, and usage stats out of the box without bloating the core binary or [assembling fragile third-party extension packs][hn-49177124].

- **Declarative prompt customization and `package_roots`**: Prompt overrides and shared bundles stay read-only and version-controlled.

  - `SystemPromptBuilder` supports per-section Markdown overrides under `.ox/prompts/` with `{{default}}`, `{{cwd}}`, and `{{model}}` placeholders.
  - `package_roots` bundles reusable configs, skills, profiles, themes, and plugins in read-only directories.

## File and Concept Mapping

| Pi / OMP                       | `oxide-code` (`ox`)                                         | Notes                                                                               |
| ------------------------------ | ----------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| Multi-provider models          | `[providers]`, `[models]`, and `models.toml`                | Cross-provider `[profiles]` and subagent model resolution                           |
| Packages                       | `package_roots` in `config.toml`                            | Read-only directories bundling configs, skills, profiles, themes, and plugins       |
| `AGENTS.md`                    | Layered `AGENTS.md`                                         | Loaded from `package_roots`, `$XDG_CONFIG_HOME/ox/`, and trusted `<workdir>/`       |
| `SYSTEM.md` / prompt overrides | `.ox/prompts/<section>.md`                                  | Override `instructions`, `memory`, `skills`, or plugin sections with `{{default}}`  |
| Skills (`SKILL.md`)            | `.agents/skills/` or `.ox/skills/`                          | Supports `activation: always`, `on-demand`, `on-files`, and `on-tools`              |
| Prompt templates               | `SKILL.md` with `user-invocable: true`                      | Invoked as `/<name> [args]` in the TUI                                              |
| TypeScript extensions          | `[[plugins]]` over `ox-protocol` v1                         | Standalone executables in any language                                              |
| Custom UI / statusline         | [`ox-plugin-statusline`][Statusline Plugin] and [Plugin UI] | ANSI SGR statuslines and fullscreen interactive views with tabs and resize handling |
| `/tree` and `/fork`            | `/side`, `/btw`, `/fork`, `/rewind`, and `ox sessions`      | Named side branches, ephemeral side questions, and non-destructive SQLite epochs    |

## Step-by-Step Migration

### 1. Configure Providers and `package_roots`

Create `$XDG_CONFIG_HOME/ox/config.toml` with your provider, models, and any shared read-only package directories under `package_roots` (see [Configuration]):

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

### 2. Port System Prompt Overrides

Keep your existing `AGENTS.md` files. If you customized `SYSTEM.md`, create `.ox/prompts/instructions.md` (trusted workspace) or `$XDG_CONFIG_HOME/ox/prompts/instructions.md` (see [System Prompt Sections]):

```markdown
{{default}}

Working directory: {{cwd}}. Keep edits focused and run tests before finishing.
```

An empty `<section>.md` file removes that built-in section cleanly.

### 3. Port Prompt Templates to `SKILL.md`

Move Pi prompt templates into `$XDG_CONFIG_HOME/ox/skills/<name>/SKILL.md` with `user-invocable: true` so they appear as `/<name>` slash commands (see [Skills]).

## For Plugin and Extension Authors

Pi and OMP extensions run in-process inside Node or Bun via TypeScript loaders (`jiti` / ESM), which couples extension reliability to runtime versions, module resolution, and host internals.

In `ox`, extensions run as standalone executables over [`ox-protocol`][Plugin Protocol]:

- **Any language, zero loader friction**: Ship a compiled Rust or Go binary, a Python script, or a Node / Bun CLI.

  - `ox` communicates strictly over stdin and stdout NDJSON without module-loader coupling.

- **Built-in interactive UI protocol**: Build custom statuslines and fullscreen tabbed views without touching host UI internals (see [Plugin UI]).

  - Emit ANSI SGR lines using the host-provided `RenderContext` (viewport size, glyph flags, and theme palette).

- **Safe failure boundaries**: Host-enforced execution limits keep the terminal responsive (see [Building Plugins]).

  - Per-request `timeout_ms`, `$/cancelRequest` cancellation, and piped stderr logging prevent a misbehaving plugin from freezing the TUI or corrupting session storage.

[Building Plugins]: ../building-plugins.md
[Configuration]: ../../reference/core/configuration.md
[hn-49177124]: https://news.ycombinator.com/item?id=49177124
[oh-my-pi-10118]: https://github.com/can1357/oh-my-pi/issues/10118
[oh-my-pi-15586]: https://github.com/can1357/oh-my-pi/issues/15586
[oh-my-pi-19040]: https://github.com/can1357/oh-my-pi/issues/19040
[Performance]: ../../reference/core/performance.md
[pi-10956]: https://github.com/earendil-works/pi/issues/10956
[pi-7011]: https://github.com/earendil-works/pi/pull/7011
[pi-7730]: https://github.com/earendil-works/pi/issues/7730
[Plugin Protocol]: ../../reference/extensions/plugin-protocol.md
[Plugin UI]: ../../reference/extensions/plugin-ui.md
[Skills]: ../../reference/extensions/skills.md
[Statusline Plugin]: ../../../plugins/ox-plugin-statusline/README.md
[System Prompt Sections]: ../../reference/core/system-prompt.md
