# Configuration Reference

`ox` loads its configuration from a TOML file passed via `-c` / `--config <path>`.

## Example

```toml
default_model = "gemini"
theme = "catppuccin-mocha"

[providers.google]
wire = "google"
api_key_file = "/path/to/gemini.key"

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
model = "gemini-4-hydrogen"
max_output_tokens = 8192
reasoning_effort = "medium"
```

## Top-Level Fields

| Field           | Type   | Required | Description                                                                                                        |
| --------------- | ------ | -------- | ------------------------------------------------------------------------------------------------------------------ |
| `default_model` | string | No       | Key in `[models.<name>]` used when `--model` is not passed on the CLI                                              |
| `theme`         | string | No       | Built-in TUI palette (`"default"`, `"catppuccin-mocha"`, `"catppuccin-latte"`) or path to a custom TOML theme file |

## `[providers.<name>]`

Each table under `[providers.<name>]` defines connection, authentication, and TLS settings for a named provider.

| Field            | Type             | Required | Description                                                                 |
| ---------------- | ---------------- | -------- | --------------------------------------------------------------------------- |
| `wire`           | string           | Yes      | Wire protocol: `"google"`, `"openai"` (alias `"open-ai"`), or `"anthropic"` |
| `base_url`       | string           | No       | Endpoint URL overriding the wire's default base URL                         |
| `api_key`        | string           | No       | Inline API key (redacted in debug output)                                   |
| `api_key_file`   | path             | No       | Path to a file containing the API key                                       |
| `auth_command`   | array of strings | No       | Command whose stdout prints a bearer token or API key                       |
| `extra_headers`  | table of strings | No       | Additional HTTP headers sent with every request (values redacted)           |
| `extra_ca_certs` | array of paths   | No       | PEM CA certificate files used for TLS verification                          |
| `no_proxy`       | boolean          | No       | Disable system and environment HTTP proxies (defaults to `false`)           |

### Credential Resolution Precedence

Provider credentials are resolved in the following order, trimming surrounding whitespace:

1. `api_key`
2. `api_key_file`
3. `auth_command`

If none of these fields are set in the provider entry, `--api-key` from the CLI is used when supplied.

## `[models.<name>]`

Each table under `[models.<name>]` binds a provider name to a wire-level model identifier.

| Field               | Type    | Required | Description                                                                            |
| ------------------- | ------- | -------- | -------------------------------------------------------------------------------------- |
| `provider`          | string  | Yes      | Key into `[providers.<name>]`                                                          |
| `model`             | string  | Yes      | Wire-level model identifier                                                            |
| `max_output_tokens` | integer | No       | Default maximum output token cap                                                       |
| `reasoning_effort`  | string  | No       | Default reasoning effort: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max` |

## `[[hooks]]`

Each `[[hooks]]` entry defines an out-of-process command hook that runs on an agent lifecycle event.

| Field        | Type             | Required | Description                                                             |
| ------------ | ---------------- | -------- | ----------------------------------------------------------------------- |
| `event`      | string           | Yes      | Lifecycle event: `"PreToolUse"`, `"PostToolUse"`, or `"Stop"`           |
| `matcher`    | string           | No       | Optional tool name filter (`"*"` or an exact tool name) for tool events |
| `command`    | array of strings | Yes      | Executable and arguments invoked when the hook fires                    |
| `timeout_ms` | integer          | No       | Per-invocation timeout in milliseconds (defaults to `30000`)            |

## `[[plugins]]`

Each `[[plugins]]` entry defines a long-lived stdio JSON-RPC 2.0 plugin process whose advertised tools are registered into the agent tool registry and shut down cleanly on exit.

| Field        | Type             | Required | Description                                                   |
| ------------ | ---------------- | -------- | ------------------------------------------------------------- |
| `name`       | string           | Yes      | Human-readable plugin name                                    |
| `command`    | array of strings | Yes      | Executable and arguments used to spawn the plugin subprocess  |
| `timeout_ms` | integer          | No       | Per-request RPC timeout in milliseconds (defaults to `30000`) |
| `env`        | table of strings | No       | Additional environment variables passed to the plugin         |
