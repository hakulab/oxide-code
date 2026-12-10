---
title: Getting Started
description: Build ox, create a minimal configuration file, and run your first prompts.
sidebar:
  order: 1
---

This guide walks through building `ox`, creating a minimal configuration file, and running your first prompts.

## Build

`oxide-code` is a Rust workspace. Build the `ox` binary from the repository root:

```bash
cargo build
```

You can invoke `./target/debug/ox` directly or run it through Cargo:

```bash
cargo run --bin ox -- --help
```

## Minimal Configuration

Create `~/.config/ox/config.toml` (or `$XDG_CONFIG_HOME/ox/config.toml`) with a provider and a default model:

```toml
default_model = "gemini"

[providers.google]
wire = "google"
api_key_file = "/path/to/gemini.key"

[models.gemini]
provider = "google"
model = "gemini-4-hydrogen"
```

For quick local testing without creating a key file, omit `api_key_file` and pass `--api-key <key>` on the command line, or set `auth_command` in the provider table.

See the [Configuration Reference][configuration] for all supported wires, credential sources, and provider options.

## First Run

`ox` loads `$XDG_CONFIG_HOME/ox/config.toml` (or `~/.config/ox/config.toml`) automatically when present, or you can pass an explicit file with `-c` / `--config` or `OX_CONFIG`:

```bash
# Launch the interactive terminal UI
ox

# Run the multi-turn agent non-interactively
ox run -p "Summarize the workspace layout"

# Send a one-shot completion without tools
ox complete -p "Explain Rust lifetimes in three sentences"
```

When no configuration file is found, `ox` requires `--model <id>` and defaults to the `google` wire.

## Next Steps

- [Configuration Reference][configuration]: providers, models, profiles, and layered `config.toml`.
- [CLI Reference][cli]: subcommands, flags, and session management.
- [Commands][commands] and [Keybindings][keybindings]: interactive slash commands and shortcuts.
- [TUI][tui] and [Themes][themes]: layout presets, statusline styles, and color palettes.
- [Official Plugins][official-plugins]: enabling MCP servers, `/stats`, or custom compaction.

[cli]: ../reference/core/cli.md
[commands]: ../reference/tui/commands.md
[configuration]: ../reference/core/configuration.md
[keybindings]: ../reference/tui/keybindings.md
[official-plugins]: ../reference/plugins/index.md
[themes]: ../reference/tui/themes.md
[tui]: ../reference/tui/tui.md
