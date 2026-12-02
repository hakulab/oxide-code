# Configuration

`ox` loads its configuration from a TOML file passed via `-c` / `--config <path>`, the `OX_CONFIG` environment variable, or XDG auto-discovery (`$XDG_CONFIG_HOME/ox/config.toml`, falling back to `~/.config/ox/config.toml`).

## Example

```toml
default_model = "gemini"
theme = "catppuccin-mocha"

[providers.google]
wire = "google"
api_key_file = "/path/to/gemini.key"
timeout_ms = 30000
max_retries = 3
retry_base_delay_ms = 500

[providers.openai]
wire = "openai"
auth_command = ["op", "read", "op://vault/openai/api-key"]
base_url = "https://api.openai.com/v1"
extra_headers = { "X-Custom-Header" = "value" }
extra_ca_certs = ["/path/to/ca.pem"]
no_proxy = false

[providers.anthropic]
wire = "anthropic"
api_key = "sk-ant-..."

[models.gemini]
provider = "google"
model = "gemini-4-neon"
max_output_tokens = 8192
reasoning_effort = "medium"

[models.gemini-fast]
provider = "google"
model = "gemini-4-hydrogen"

[profiles]
default = "gemini"
fast = "gemini-fast"

[[hooks]]
event = "PreToolUse"
matcher = "mcp__*"
command = ["/path/to/check-mcp-tool.sh"]
timeout_ms = 5000
on_error = "block"

[[plugins]]
name = "mcp"
command = ["ox-plugin-mcp", "--config", "/path/to/mcp.toml"]
timeout_ms = 30000
env = { RUST_LOG = "info" }
```

## Top-Level Fields

| Field           | Type     | Default | Description                                                                                                        |
| --------------- | -------- | ------- | ------------------------------------------------------------------------------------------------------------------ |
| `default_model` | `string` | None    | Key in `[models.<name>]` used when `--model` is not passed on the CLI                                              |
| `theme`         | `string` | None    | Built-in TUI palette (`"default"`, `"catppuccin-mocha"`, `"catppuccin-latte"`) or path to a custom TOML theme file |

## `[providers.<name>]`

Each table under `[providers.<name>]` defines connection, authentication, and TLS settings for a named provider.

| Field                 | Type                  | Default  | Description                                                                 |
| --------------------- | --------------------- | -------- | --------------------------------------------------------------------------- |
| `wire`                | `string`              | Required | Wire protocol: `"google"`, `"openai"` (alias `"open-ai"`), or `"anthropic"` |
| `base_url`            | `string`              | None     | Endpoint URL overriding the wire's default base URL                         |
| `api_key`             | `string`              | None     | Inline API key (redacted in debug output)                                   |
| `api_key_file`        | `path`                | None     | Path to a file containing the API key                                       |
| `auth_command`        | `string[]`            | None     | Command whose stdout prints a bearer token or API key                       |
| `extra_headers`       | `map<string, string>` | None     | Additional HTTP headers sent with every request (values redacted)           |
| `extra_ca_certs`      | `path[]`              | None     | PEM CA certificate files used for TLS verification                          |
| `no_proxy`            | `boolean`             | `false`  | Disable system and environment HTTP proxies                                 |
| `timeout_ms`          | `integer`             | None     | Per-request HTTP timeout in milliseconds                                    |
| `max_retries`         | `integer`             | None     | Maximum number of retry attempts for transient HTTP or transport errors     |
| `retry_base_delay_ms` | `integer`             | None     | Base backoff delay in milliseconds between retry attempts                   |

### Credential Resolution Precedence

Provider credentials are resolved in the following order, trimming surrounding whitespace:

1. `api_key`
2. `api_key_file`
3. `auth_command`

If none of these fields are set in the provider entry, `--api-key` from the CLI is used when supplied.

## `[models.<name>]`

Each table under `[models.<name>]` binds a provider name to a wire-level model identifier.

| Field               | Type      | Default  | Description                                                                            |
| ------------------- | --------- | -------- | -------------------------------------------------------------------------------------- |
| `provider`          | `string`  | Required | Key into `[providers.<name>]`                                                          |
| `model`             | `string`  | Required | Wire-level model identifier                                                            |
| `max_output_tokens` | `integer` | None     | Default maximum output token cap                                                       |
| `reasoning_effort`  | `string`  | None     | Default reasoning effort: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max` |

## `[profiles]`

An optional table mapping user-defined profile names to keys in `[models.<name>]`. When a requested profile is not found, `ox` falls back to `default_model`. See the [Models](models.md) reference for catalog and profile details.

## `[memory]`

Optional per-project memory directory settings. See the [Memory](memory.md) reference for layout and prompt injection details.

| Key    | Type     | Default    | Description                                                                                                                                     |
| ------ | -------- | ---------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `mode` | `string` | `"global"` | `"global"` (`$XDG_DATA_HOME/ox/memory/<project-key>/` or `~/.local/share/ox/memory/<project-key>/`) or `"local"` (`<project-root>/.ox/memory/`) |
| `dir`  | `path`   | None       | Explicit directory override (absolute paths are used as-is, and relative paths resolve against the project root)                                |

## `[[hooks]]`

Each `[[hooks]]` entry defines an out-of-process command hook that runs on an agent lifecycle event.

| Field        | Type       | Default   | Description                                                                                                                     |
| ------------ | ---------- | --------- | ------------------------------------------------------------------------------------------------------------------------------- |
| `event`      | `string`   | Required  | Lifecycle event: `"SessionStart"`, `"SessionEnd"`, `"UserPromptSubmit"`, `"PreToolUse"`, `"PostToolUse"`, `"TurnEnd"`, `"Stop"` |
| `matcher`    | `string`   | None      | Optional tool name filter (exact name or `*` glob, such as `"mcp__*"`) for tool events                                          |
| `command`    | `string[]` | Required  | Executable and arguments invoked when the hook fires                                                                            |
| `timeout_ms` | `integer`  | `30000`   | Per-invocation timeout in milliseconds                                                                                          |
| `on_error`   | `string`   | `"allow"` | Error policy for blocking-capable events: `"allow"` (fail open) or `"block"` (fail closed)                                      |

## `[[plugins]]`

Each `[[plugins]]` entry defines a long-lived stdio JSON-RPC 2.0 plugin process whose advertised tools are registered into the agent tool registry and shut down cleanly on exit.

| Field        | Type                  | Default  | Description                                                  |
| ------------ | --------------------- | -------- | ------------------------------------------------------------ |
| `name`       | `string`              | Required | Human-readable plugin name                                   |
| `command`    | `string[]`            | Required | Executable and arguments used to spawn the plugin subprocess |
| `timeout_ms` | `integer`             | `30000`  | Per-request RPC timeout in milliseconds                      |
| `env`        | `map<string, string>` | None     | Additional environment variables passed to the plugin        |
