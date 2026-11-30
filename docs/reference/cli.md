# CLI Reference

`ox` runs interactively in the terminal by default and supports headless execution for scripts and automation.

## Usage

```bash
ox [OPTIONS] [SUBCOMMAND]
```

## Common Options

| Flag                   | Description                                                                  |
| ---------------------- | ---------------------------------------------------------------------------- |
| `-p, --print <PROMPT>` | Run a one-shot prompt in headless mode and write the response to `stdout`.   |
| `-m, --model <MODEL>`  | Override the active model ID or workload tier for the session.               |
| `-c, --config <PATH>`  | Load an explicit `config.toml` file in addition to default config discovery. |
| `-h, --help`           | Print help information.                                                      |
| `-V, --version`        | Print version information.                                                   |

## Subcommands

| Subcommand        | Description                                                                |
| ----------------- | -------------------------------------------------------------------------- |
| `ox config check` | Validate layered `config.toml` files and report schema or provider errors. |

## Environment Variables

| Variable            | Description                                                                                      |
| ------------------- | ------------------------------------------------------------------------------------------------ |
| `OX_CONFIG_DIR`     | Override the user configuration directory (defaults to `$XDG_CONFIG_HOME/ox` or `~/.config/ox`). |
| `OX_MODEL`          | Override the default model ID or workload tier.                                                  |
| `ANTHROPIC_API_KEY` | Fallback API key for providers using the `anthropic` wire.                                       |
| `OPENAI_API_KEY`    | Fallback API key for providers using the `openai` wire.                                          |
| `GEMINI_API_KEY`    | Fallback API key for providers using the `google` wire.                                          |
| `RUST_LOG`          | Control diagnostic log verbosity (for example, `ox_core=debug`).                                 |
