# Getting Started

This guide covers building `ox`, configuring an LLM provider, and running the currently shipped CLI and terminal UI.

## Prerequisites and Build

`oxide-code` is a Rust workspace. Build the `ox` binary from the repository root:

```bash
cargo build
```

Run it directly with Cargo during development, or invoke `./target/debug/ox`:

```bash
cargo run --bin ox -- --help
```

## Configure a Provider

Create a TOML configuration file (for example `ox.toml`) and pass it with `--config <path>` (`-c <path>`).

```toml
default_model = "gemini"

[providers.google]
wire = "google"
api_key_file = "/path/to/gemini.key"

[providers.openai]
wire = "openai"
auth_command = ["op", "read", "op://vault/openai/api-key"]
# Optional overrides:
# base_url = "https://api.openai.com/v1"
# extra_headers = { "X-Custom-Header" = "value" }
# extra_ca_certs = ["/path/to/ca.pem"]
# no_proxy = false

[providers.anthropic]
wire = "anthropic"
api_key = "sk-ant-..."

[models.gemini]
provider = "google"
model = "gemini-2.5-flash"
# Optional defaults:
# max_output_tokens = 8192
# reasoning_effort = "medium" # off | minimal | low | medium | high | xhigh | max
```

### Provider Fields

- `wire`: Protocol spoken by the provider: `"google"`, `"openai"`, or `"anthropic"`.
- Credentials (resolved in order, trimming whitespace):
  1. `api_key`: Inline API key string.
  2. `api_key_file`: Path to a file containing the API key.
  3. `auth_command`: Command array whose stdout prints the token or API key.
- `base_url`: Optional endpoint URL overriding the wire default.
- `extra_headers`: Optional table of HTTP headers sent with every request.
- `extra_ca_certs`: Optional list of PEM CA certificate files for TLS verification.
- `no_proxy`: Set to `true` to bypass system and environment HTTP proxies.

Without `--config`, `ox` requires `--model <id>` and defaults to the `google` wire (using `--api-key` or the wire's environment variable).

## Quick Start

All subcommands accept `-c`/`--config`, `-m`/`--model`, `-s`/`--system`, `--base-url`, `--api-key`, and `--reasoning-effort`.

### Interactive TUI

Running `ox` with no subcommand (or `ox chat`) launches the interactive terminal UI with built-in tools:

```bash
ox -c ox.toml
ox chat -c ox.toml -m gemini -C /path/to/repo --max-turns 20
```

| Key                        | Action                        |
| -------------------------- | ----------------------------- |
| `Enter`                    | Submit prompt (when idle)     |
| `Shift+Enter`, `Alt+Enter` | Insert newline                |
| `Left`, `Right`            | Move cursor left or right     |
| `Home`, `End`              | Jump to start or end of input |
| `Backspace`, `Delete`      | Delete character              |
| `Up`, `Down`               | Scroll transcript by 1 line   |
| `PageUp`, `PageDown`       | Scroll transcript by 5 lines  |
| `Ctrl+C`, `Esc`            | Quit                          |
| `Ctrl+D`                   | Quit when input is empty      |

### Headless Agent

Use `ox run` to execute the multi-turn agent loop non-interactively and stream output to stdout:

```bash
ox run -c ox.toml -p "Summarize the workspace layout"
ox run -c ox.toml -C /path/to/repo --max-turns 10 -p "Run the test suite"
```

### One-Shot Completion

Use `ox complete` to send a single prompt directly to the model without tools:

```bash
ox complete -c ox.toml -p "Explain Rust lifetimes in three sentences"
```

## Managing Sessions

`ox run` persists conversation history to a SQLite database by default (`$XDG_DATA_HOME/ox/sessions.db`, falling back to `~/.local/share/ox/sessions.db`). Override the path with `--session-db <path>`.

```bash
# Resume the most recently updated session
ox run -c ox.toml --continue -p "Now check the second crate"

# Resume a specific session by ID
ox run -c ox.toml --session <id> -p "Continue from where we left off"

# Run without reading or writing session state
ox run -c ox.toml --no-session -p "Quick one-off check"

# List or delete stored sessions
ox sessions list
ox sessions delete <id>
```

## Hooks Overview

You can configure out-of-process command hooks in `config.toml` via `[[hooks]]`. Hooks receive a JSON payload on stdin for `PreToolUse`, `PostToolUse`, or `Stop` lifecycle events:

```toml
[[hooks]]
event = "PreToolUse"
matcher = "*" # "*" or an exact tool name; omit to match all
command = ["/path/to/hook-script"]
timeout_ms = 30000 # optional; defaults to 30000 ms
```

## Next Steps

- [Documentation Index](../README.md) — full layout of guides, references, and architecture docs
- [Architecture Overview](../architecture/overview.md) — workspace crates and dependency boundaries
- [Testing](../testing.md) — offline test suites and opt-in live provider tests
