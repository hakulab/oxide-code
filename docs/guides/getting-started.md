# Getting Started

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

Create a TOML configuration file (for example `ox.toml`) with a provider and a default model:

```toml
default_model = "gemini"

[providers.google]
wire = "google"
api_key_file = "/path/to/gemini.key"

[models.gemini]
provider = "google"
model = "gemini-4-hydrogen"
```

See the [Configuration Reference](../reference/configuration.md) for all supported wires (`google`, `openai`, `anthropic`), credential sources, and provider options.

## First Run

Pass your configuration file with `-c` / `--config`:

```bash
# Launch the interactive terminal UI
ox -c ox.toml

# Run the multi-turn agent non-interactively
ox run -c ox.toml -p "Summarize the workspace layout"

# Send a one-shot completion without tools
ox complete -c ox.toml -p "Explain Rust lifetimes in three sentences"
```

Without `--config`, `ox` requires `--model <id>` and defaults to the `google` wire.

## Next Steps

- [CLI Reference](../reference/cli.md): subcommands, flags, session management, and TUI keybindings.
- [Configuration Reference](../reference/configuration.md): full `config.toml` schema and credential precedence.
- [Architecture Overview](../architecture/overview.md): workspace crates and dependency boundaries.
