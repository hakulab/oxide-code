# Configuration

`ox` loads its configuration from a TOML file passed via `-c` / `--config <path>`, the `OX_CONFIG` environment variable, or XDG auto-discovery (`$XDG_CONFIG_HOME/ox/config.toml`, falling back to `~/.config/ox/config.toml`).

Configuration loading is strictly read-only: `ox` follows symlinks and never creates or mutates files inside its configuration directory, so Nix, Home Manager, or dotfile-managed read-only trees work without wrapper scripts.

## Directory Layout and Layering

Alongside `config.toml`, a configuration root may organize definitions into drop-ins and per-kind directories:

```text
$XDG_CONFIG_HOME/ox/
├── config.toml            # Base settings and optional inline tables
├── config.d/*.toml        # Preference drop-ins, merged in filename order
├── providers/<name>.toml  # One ProviderConfig per file (stem = provider name)
├── models/<name>.toml     # One ModelConfig per file (stem = model key)
├── profiles/<name>.toml   # One profile per file (`model = "<key>"`)
├── hooks/<name>.toml      # One HookConfig per file, appended in filename order
├── plugins/<name>.toml    # One PluginConfig per file, appended in filename order
├── themes/<name>.toml     # Custom theme files, resolvable by bare stem name
└── tui/<name>.toml        # Custom TUI preset files, resolvable by bare stem name
```

Hidden files (leading `.`) and non-`.toml` files are ignored. Layers merge deterministically from lowest to highest precedence:

1. Declared `package_roots` (in list order, deduplicated by canonical path)
2. `config.toml`
3. `config.d/*.toml` (lexicographical filename order)
4. Per-kind directories (`providers/`, `models/`, `profiles/`, `hooks/`, `plugins/`, `themes/`, `tui/`)
5. CLI flags (`--model`, `--base-url`, `--api-key`, `--reasoning-effort`)

Map entries (`providers`, `models`, `profiles`) override by key, lists (`hooks`, `plugins`) append in order, and scalars (`default_model`, `theme`) take the highest-precedence non-empty value.

## Package Roots

`package_roots` (alias `packages`) lists directories that bundle reusable declarative configuration and resources using the same layout:

```text
<package-root>/
├── package.toml           # Optional manifest (`name = "..."`)
├── config.toml            # Named entries and list items only
├── config.d/*.toml        # Additional drop-in entries
├── providers/<name>.toml  # Reusable provider definitions
├── models/<name>.toml     # Reusable model definitions
├── profiles/<name>.toml   # Reusable profile definitions
├── hooks/<name>.toml      # Reusable hooks
├── plugins/<name>.toml    # Reusable plugins
├── themes/<name>.toml     # Themes selectable by bare name
├── tui/<name>.toml        # TUI presets selectable by bare name
├── skills/                # Skill directories (`SKILL.md`)
├── prompts/               # Prompt section overrides
└── AGENTS.md              # Package-level instructions
```

Relative package root paths resolve against the configuration root directory. Symlinks are followed and roots are deduplicated by canonical path. Package roots may contribute only named entries and list items: setting `default_model`, `theme`, `[memory]`, or `package_roots` inside a package root fails with an error naming the package and file.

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

| Field           | Type     | Default | Description                                                                                                                                         |
| --------------- | -------- | ------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `default_model` | `string` | None    | Key in `[models.<name>]` used when `--model` is not passed on the CLI                                                                               |
| `theme`         | `string` | None    | Built-in TUI palette (`"default"`, `"catppuccin-mocha"`, `"catppuccin-latte"`), bare `themes/<name>.toml` stem, or path to a custom TOML theme file |
| `package_roots` | `path[]` | `[]`    | Declarative package root directories (alias: `packages`) loaded in list order before user configuration                                             |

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

| Field  | Type     | Default    | Description                                                                                                                                     |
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

## `[tui]`

Optional declarative TUI layout, input box, transcript chrome, and glyph settings. Effective TUI settings resolve with 4-layer precedence from lowest to highest:

1. Built-in `tui/default.toml`
2. Active theme `[tui]` defaults
3. Selected `[tui] preset` (`tui/<name>.toml` or built-in preset)
4. Explicit user `[tui]` overrides in `config.toml` and `config.d/*.toml`

| Field    | Type     | Default | Description                                                                                                                                |
| -------- | -------- | ------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `preset` | `string` | None    | Built-in TUI preset (`"default"`, `"ascii"`, `"nerd"`, `"compact"`), bare `tui/<name>.toml` stem, or path to a custom TUI preset TOML file |

### `[tui.layout]`

| Field       | Type       | Default                                 | Description                                                                              |
| ----------- | ---------- | --------------------------------------- | ---------------------------------------------------------------------------------------- |
| `slots`     | `string[]` | `["transcript", "input", "statusline"]` | Ordered vertical slots: `"header"`, `"transcript"`, `"input"`, `"statusline"`, `"hints"` |
| `padding_x` | `integer`  | `1`                                     | Horizontal padding in terminal columns applied to borderless panes                       |

### `[tui.input]`

| Field         | Type      | Default                     | Description                                                                 |
| ------------- | --------- | --------------------------- | --------------------------------------------------------------------------- |
| `border`      | `string`  | `"top_bottom"`              | Input box border style: `"top_bottom"`, `"rounded"`, `"plain"`, or `"none"` |
| `prompt`      | `string`  | `"❯ "`                      | Prompt prefix rendered before the first input line                          |
| `placeholder` | `string`  | `"Ask anything... (/help)"` | Muted placeholder shown when the input buffer is empty                      |
| `padding_x`   | `integer` | `1`                         | Horizontal padding in terminal columns inside the input box                 |
| `min_height`  | `integer` | `1`                         | Minimum visible content rows in the input box                               |
| `max_height`  | `integer` | `6`                         | Maximum visible content rows in the input box                               |

### `[tui.chrome]`

| Field               | Type      | Default        | Description                                                                       |
| ------------------- | --------- | -------------- | --------------------------------------------------------------------------------- |
| `transcript_border` | `boolean` | `false`        | Draw a box border around the transcript pane                                      |
| `message_style`     | `string`  | `"accent_bar"` | Message presentation: `"accent_bar"`, `"prompt"`, `"prefix"`, or `"box"`          |
| `tool_style`        | `string`  | `"compact"`    | Tool call presentation: `"compact"` or `"card"`                                   |
| `density`           | `string`  | `"normal"`     | Vertical spacing between transcript entries: `"compact"`, `"normal"`, `"relaxed"` |
| `show_dividers`     | `boolean` | `false`        | Draw horizontal divider rules between transcript entries                          |

### `[tui.glyphs]`

| Field              | Type     | Default | Description                                             |
| ------------------ | -------- | ------- | ------------------------------------------------------- |
| `accent_bar`       | `string` | `"▎ "`  | Left accent bar prefix for user and thinking messages   |
| `tool_collapsed`   | `string` | `"▸"`   | Fold marker for collapsed tool calls                    |
| `tool_expanded`    | `string` | `"▾"`   | Fold marker for expanded tool calls                     |
| `tool_ok`          | `string` | `"✓"`   | Status icon for successful tool calls                   |
| `tool_error`       | `string` | `"✗"`   | Status icon for failed tool calls                       |
| `tool_running`     | `string` | `"⋯"`   | Status icon for running tool calls                      |
| `status_separator` | `string` | `" · "` | Separator placed between statusline and header segments |
