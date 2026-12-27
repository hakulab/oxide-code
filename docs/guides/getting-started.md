---
title: Getting Started
description: Install ox, create a minimal configuration file, and run your first prompts.
---

This guide walks through installing `ox`, creating a minimal configuration file, and running your first prompts.

## Install

### Homebrew

Available on macOS and Linux:

```bash
brew install hakulab/tap/oxide-code
```

### Prebuilt Release Binaries

Choose a tag on [GitHub Releases]. Replace `<tag>` with the full tag (including the leading `v`) and `<target>` with `aarch64-apple-darwin` (macOS Apple Silicon) or `x86_64-unknown-linux-gnu` (Linux x86_64).

```bash
curl -fsSL \
  "https://github.com/hakulab/oxide-code/releases/download/<tag>/oxide-code-<target>.tar.gz" \
  | tar -xz
```

Install `ox` in a directory on `PATH` and keep the bundled `ox-plugin-*` binaries and `packages/` directory alongside it. The release includes a `.sha256` checksum and a build attestation for each archive.

### Nix

```bash
nix run github:hakulab/oxide-code
```

See [Nix] for flake outputs, overlays, and Home Manager setup.

### Build from Source

Requires Rust 1.96 or newer:

```bash
git clone https://github.com/hakulab/oxide-code.git
cd oxide-code
cargo build --release --locked
```

Compiled binaries are written to `target/release/`.

## Minimal Configuration

Create `$XDG_CONFIG_HOME/ox/config.toml` (default: `~/.config/ox/config.toml`) with a provider and a default model. Pick the block that matches your provider:

### Google Gemini

```toml title="config.toml"
default_model = "gemini"

[providers.google]
wire = "google"
api_key_file = "/path/to/gemini.key"

[models.gemini]
provider = "google"
model = "gemini-helium"
```

### Anthropic

```toml title="config.toml"
default_model = "claude"

[providers.anthropic]
wire = "anthropic"
api_key_file = "/path/to/anthropic.key"

[models.claude]
provider = "anthropic"
model = "claude-sonnet-5-5"
```

### OpenAI

Using an API key file:

```toml title="config.toml"
default_model = "gpt"

[providers.openai]
wire = "openai"
api_key_file = "/path/to/openai.key"

[models.gpt]
provider = "openai"
model = "gpt-6.3-astra"
```

Or using a ChatGPT / Codex subscription via [`ox-plugin-auth-openai`][OpenAI Auth Plugin] (authenticate once with `ox auth login openai-sub` or TUI `/login`):

```toml title="config.toml"
default_model = "gpt"

[providers.openai-sub]
wire = "openai"
auth_plugin = "auth-openai"

[models.gpt]
provider = "openai-sub"
model = "gpt-6.3-astra"
```

For quick local testing without creating a key file, omit `api_key_file` and pass `--api-key <key>`, export the provider's fallback environment variable, or set `auth_command` (see [Credential Resolution Precedence]).

See the [Configuration Reference] for all supported wires, credential sources, and provider options.

## First Run

Run [`ox doctor`][cli-doctor] to verify your configuration, credentials, plugins, and storage paths offline before starting a session:

```bash
ox doctor
```

`ox` loads your `config.toml` automatically when present, or you can pass an explicit file with `--config` or `OX_CONFIG`:

```bash
# Launch the interactive terminal UI
ox

# Run the multi-turn agent non-interactively
ox run -p "Summarize the workspace layout"

# Send a one-shot completion without tools
ox complete -p "Explain Rust lifetimes in three sentences"
```

`ox` looks for official plugins beside its executable and on `PATH`. See [Official Plugins] for activation requirements.

By default (`[daemon].enabled = "auto"`), local `ox` and `ox run` sessions transparently share an on-demand local [daemon][Daemon] that exits automatically after idle timeout. Pass `--no-daemon` (or set `OX_NO_DAEMON=1`) to run standalone.

When you open an untrusted workspace interactively, `ox` asks whether to load project-local resources. It saves approvals in `$XDG_STATE_HOME/ox/trusted.toml` and asks again on the next interactive launch if you decline (see [Project Trust]).

Without configuration, `ox` uses the `google` wire. Pass `--model <id>` or use `--profile` to select a discovered [profile][Profiles] that specifies a [model][Models].

## Next Steps

- [Comparison & Migration]: compare harnesses and run agent-driven migration skills from Claude Code, Codex, Pi / OMP, OpenCode, or DSH
- [Configuration Reference]: providers, models, profiles, and layered `config.toml`
- [CLI Reference]: subcommands, flags, and session management
- [Daemon]: local session host daemon, routing modes, and service supervision
- [Commands] and [Keybindings]: interactive slash commands and shortcuts
- [TUI] and [Themes]: layout presets, statusline styles, and color palettes
- [Official Plugins]: enabling MCP servers, `/stats`, guard hooks, or custom compaction

[CLI Reference]: ../reference/core/cli.md
[cli-doctor]: ../reference/core/cli.md#ox-doctor
[Commands]: ../reference/tui/commands.md
[Comparison & Migration]: migrating/index.md
[Configuration Reference]: ../reference/core/configuration.md
[Credential Resolution Precedence]: ../reference/core/configuration.md#credential-resolution-precedence
[Daemon]: ../reference/core/daemon.md
[GitHub Releases]: https://github.com/hakulab/oxide-code/releases
[Keybindings]: ../reference/tui/keybindings.md
[Models]: ../reference/core/models.md
[Nix]: nix.md
[Official Plugins]: ../reference/plugins/index.md
[OpenAI Auth Plugin]: ../../plugins/ox-plugin-auth-openai/README.md
[Profiles]: ../reference/extensions/subagents.md#profile-discovery-and-trust-gating
[Project Trust]: ../reference/core/trust.md
[Themes]: ../reference/tui/themes.md
[TUI]: ../reference/tui/tui.md
