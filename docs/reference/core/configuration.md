---
title: Configuration
description: Read-only TOML configuration discovery, layering, drop-ins, and schema reference.
sidebar:
  order: 1
---

`ox` loads its primary TOML configuration file from the first matching source:

1. `--config <path>`
2. `OX_CONFIG` environment variable
3. `$XDG_CONFIG_HOME/ox/config.toml`

Paths using `$XDG_CONFIG_HOME`, `$XDG_DATA_HOME`, and `$XDG_STATE_HOME` follow the XDG Base Directory Specification (`~/.config`, `~/.local/share`, and `~/.local/state` when unset or empty).

Configuration loading is strictly read-only: `ox` follows symlinks and never creates or mutates files inside its configuration directory, so Nix, Home Manager, or dotfile-managed read-only trees work without wrapper scripts.

## Where `ox` Stores Files

| Path                                                 | Mode       | Purpose                                                                                                                                                              |
| ---------------------------------------------------- | ---------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `$XDG_CONFIG_HOME/ox/config.toml`, `config.d/*.toml` | Read-only  | Primary TOML configuration and lexicographically merged preference drop-ins                                                                                          |
| `$XDG_CONFIG_HOME/ox/<kind>/`                        | Read-only  | User providers, models, profiles, hooks, plugins, themes, TUI presets, and skills                                                                                    |
| `$XDG_CONFIG_HOME/ox/models.toml`, `.ox/models.toml` | Read-only  | Local model catalog and pricing overrides (project file requires workspace trust)                                                                                    |
| `.ox/` and `.agents/skills/`                         | Read-only  | Project prompts, profiles, skills, goal, guard, and MCP configs (requires trust)                                                                                     |
| `$XDG_DATA_HOME/ox/sessions.db`                      | Read-write | SQLite session transcripts, blobs, and compaction epochs (`--session-db`, see [Sessions])                                                                            |
| `$XDG_STATE_HOME/ox/schedules.json`                  | Read-write | Private (`0600`) persisted timers and cron jobs managed by [`ox-plugin-schedule`][Schedule Plugin] (`OX_SCHEDULE_STORE`)                                             |
| `$XDG_STATE_HOME/ox/stats.db`                        | Read-write | SQLite usage and tool telemetry managed by [`ox-plugin-stats`][Stats Plugin] (`OX_STATS_DB`)                                                                         |
| `$XDG_STATE_HOME/ox/reports/`                        | Read-write | Offline analytics reports written by `/stats report` (`OX_STATS_REPORT_DIR`)                                                                                         |
| `$XDG_STATE_HOME/ox/tui-hints.json`                  | Read-write | TUI contextual hint display counts, dismissals, and demonstrated-feature retirements                                                                                 |
| `$XDG_STATE_HOME/ox/history.jsonl`                   | Read-write | Persistent per-project composer prompt history (`0600`, lock-coordinated JSONL)                                                                                      |
| `$XDG_STATE_HOME/ox/trusted.toml`                    | Read-write | Canonicalized trusted workspace roots updated atomically (see [Project Trust])                                                                                       |
| `$XDG_STATE_HOME/ox/logs/ox.log`                     | Read-write | Rotating scrubbed diagnostic logs (see [Logging])                                                                                                                    |
| `$XDG_STATE_HOME/ox/daemon.log`                      | Read-write | Stderr log file for background and auto-started `ox daemon` processes                                                                                                |
| `$XDG_STATE_HOME/ox/mcp-tokens.json`                 | Read-write | Private (`0600`) OAuth 2.1 tokens persisted by [`ox-plugin-mcp`][MCP Plugin] (coordinated by `.lock`)                                                                |
| `$XDG_STATE_HOME/ox/openai-auth.json`                | Read-write | Private (`0600`) OAuth tokens persisted by [`ox-plugin-auth-openai`][OpenAI Auth Plugin] (coordinated by `.lock`)                                                    |
| `$XDG_STATE_HOME/ox/tool-outputs/`                   | Read-write | Private (`0700` / `0600`) spilled outputs for oversized tool results (skipped if XDG state home is unavailable)                                                      |
| `$XDG_RUNTIME_DIR/ox/daemon.sock`                    | Read-write | Private (`0600`) Unix domain socket for `ox daemon` (falls back to `$XDG_STATE_HOME/ox/`)                                                                            |
| `$XDG_RUNTIME_DIR/ox/peers/`                         | Read-write | Live cross-process session peer registry records and sockets (falls back to `$XDG_STATE_HOME/ox/peers/`)                                                             |
| `$XDG_RUNTIME_DIR/ox/statusline.sock`                | Read-write | Private (`0600`) Unix domain socket for [`ox-plugin-statusline`][Statusline Plugin] (`OX_STATUSLINE_SOCK`, falls back to `${TMPDIR:-/tmp}/ox-<uid>/statusline.sock`) |

## Directory Layout and Layering

Alongside `config.toml`, a configuration root may organize definitions into drop-ins and per-kind directories:

```text
$XDG_CONFIG_HOME/ox/
├── config.toml            # Base settings and optional inline tables
├── config.d/*.toml        # Preference drop-ins, merged in filename order
├── providers/<name>.toml  # One provider per file (stem = provider name)
├── models/<name>.toml     # One model per file (stem = model key)
├── profiles/<name>.toml   # One profile per file (stem = profile name)
├── profiles/<name>.md     # Markdown profile with YAML frontmatter
├── hooks/<name>.toml      # One hook per file, appended in filename order
├── plugins/<name>.toml    # One plugin per file, appended in filename order
├── themes/<name>.toml     # Custom themes, resolvable by bare stem name
├── tui/<name>.toml        # Custom TUI presets, resolvable by stem name
├── skills/                # User-scoped skill directories (`SKILL.md`)
├── prompts/               # User-scoped prompt section overrides
└── AGENTS.md              # User-scoped instructions
```

Hidden files (leading `.`) are ignored. `profiles/` loads `.toml` files first and `.md` files second (so Markdown overrides TOML on key collisions within the same directory), while the other per-kind directories load `.toml` files. Layers merge deterministically from lowest to highest precedence:

1. Auto-discovered bundled resource packages (`packages/*`, deduplicated by canonical path)
2. Declared `package_roots` (in list order, deduplicated by canonical path)
3. `config.toml`
4. `config.d/*.toml` (lexicographical filename order)
5. Per-kind directories listed above
6. CLI flags (see [Provider Flags])

Merge behavior depends on value kind:

- **Named maps** (`providers`, `models`, `profiles`): replace whole entries by key.
- **Lists** (`hooks`, `plugins`): append in order (`package_roots` appends unique entries).
- **Nested tables** (see [Agent Behavior], [Extensions], and [TUI][tui-section] below): merge recursively by key.
- **Scalars**: take the highest-precedence non-empty value.

## Package Roots

`package_roots` lists directories that bundle reusable declarative configuration and resources using the same layout as `$XDG_CONFIG_HOME/ox/` above, plus an optional `package.toml` manifest.

If you list a bundled package in `package_roots`, even through a symlink, `ox` loads it only at its first explicit position, giving it precedence over automatically discovered packages.

### Bundled Resource Packages

`ox` auto-discovers native resource packages containing `package.toml` at lowest precedence (`workspace > user config > explicit package_roots > bundled packages`), deduplicated by canonical path. Search locations load from lowest to highest precedence:

1. `<exe-dir>/packages/*`: extracted release archives
2. `<exe-dir>/../share/ox/packages/*`: Homebrew and FHS installs
3. `<dir>/ox/packages/*` for each entry in `$XDG_DATA_DIRS`: wrapped Nix packages, where earlier `XDG_DATA_DIRS` entries take precedence
4. `$XDG_DATA_HOME/ox/packages/*`: Home Manager and user data installs

Bundled packages load even without a user `config.toml`, and `ox doctor` reports all discovered packages.

### `package.toml` Manifest

```toml title="package.toml"
name = "default"
version = "0.2.0"
description = "Official bundled resources for oxide-code"
license = "MIT"
authors = ["hakulab"]
homepage = "https://ox.hakula.xyz"
repository = "https://github.com/hakulab/oxide-code"
min_ox_version = "0.2.0"
```

All fields are optional, and unknown keys are ignored for forward compatibility:

| Field            | Type       | Default        | Description                                           |
| ---------------- | ---------- | -------------- | ----------------------------------------------------- |
| `name`           | `string`   | directory name | Human-readable package name                           |
| `version`        | `string`   | None           | Semantic version of the package                       |
| `description`    | `string`   | None           | Short summary of the package                          |
| `license`        | `string`   | None           | SPDX license identifier                               |
| `authors`        | `string[]` | `[]`           | Package authors                                       |
| `homepage`       | `string`   | None           | Package homepage URL                                  |
| `repository`     | `string`   | None           | Source repository URL                                 |
| `min_ox_version` | `string`   | None           | Minimum `ox` semantic version required by the package |

If the running version of `ox` is older than `min_ox_version` or the declared version is invalid, `ox` logs a warning and continues loading the package. `ox doctor` reports the same warning.

Package roots follow these rules:

- **Path resolution**: Relative package root paths resolve against the configuration root directory. Symlinks are followed, and roots are deduplicated by canonical path.
- **Reusable definitions**: Package roots supply named providers, models, profiles, hooks, plugins, and converters, along with overridable `[mcp]`, `[guard]`, `[compaction]`, `[tui]`, `[statusline]`, and `[keybindings]` defaults, without taking over user-global preferences or security boundaries.
- **Resource discovery**: `skills/`, `prompts/`, and `AGENTS.md` are discovered across bundled packages, explicit `package_roots`, and the user configuration root, deduplicated by canonical path (see [Skills] and [System Prompt] for precedence order).
- **Disallowed keys**: Package roots cannot set user-scoped, security, or chaining keys: `default_model`, `max_stop_blocks`, `session_mode`, `theme`, `attachments.policy`, `attachments.max_bytes`, `package_roots`, `sandbox`, `acp`, or `daemon` (setting any of these returns a configuration error).

## Example

```toml title="config.toml"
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
model = "gemini-helium"

[profiles]
default = "gemini"
fast = "gemini-fast"

[[hooks]]
event = "PreToolUse"
matchers = ["github__*"]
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

| Field             | Type      | Default | Description                                                                                                                         |
| ----------------- | --------- | ------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| `default_model`   | `string`  | None    | Key in `[models]` used when neither `--model` nor the selected profile specifies a model                                            |
| `max_stop_blocks` | `integer` | `3`     | Maximum `Stop` hook blocks allowed in a single agent run (`0` disables blocking `Stop` hooks)                                       |
| `session_mode`    | `string`  | None    | Default [session mode][Permissions], overridden by `--mode`                                                                         |
| `theme`           | `string`  | None    | Built-in or custom theme name (default `"catppuccin-mocha"`), bare `themes/<name>.toml` stem, or path to a TOML file (see [Themes]) |
| `package_roots`   | `path[]`  | `[]`    | Declarative package root directories loaded in list order before user configuration                                                 |

## Models and Providers

### `[providers.<name>]`

Each table under `[providers.<name>]` defines connection, authentication, and TLS settings for a named provider.

With `wire = "openai"`, `ox` sends the session ID to the Responses API as `prompt_cache_key` on agent turns. Ephemeral sessions and subagents use their own generated keys.

`ox` follows only HTTP 307 and 308 provider redirects that keep the same scheme, host, and port. It truncates oversized HTTP error bodies and rejects oversized SSE events, including events split across multiple `data:` lines.

| Field                 | Type                  | Default  | Description                                                                                                                                 |
| --------------------- | --------------------- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `wire`                | `string`              | Required | Wire protocol: `"google"`, `"openai"`, or `"anthropic"`                                                                                     |
| `base_url`            | `string`              | None     | Endpoint URL overriding the wire's default base URL                                                                                         |
| `api_key`             | `string`              | None     | Inline API key (redacted in debug output)                                                                                                   |
| `api_key_file`        | `path`                | None     | Path to a file containing the API key                                                                                                       |
| `auth_plugin`         | `string`              | None     | Name of a `provider_auth` plugin (such as `"auth-openai"`) that resolves dynamic credentials, headers, base URL, and wire hints             |
| `auth_account`        | `string`              | None     | Optional account selector forwarded to `auth_plugin` requests                                                                               |
| `auth_command`        | `string[]`            | None     | Command whose stdout prints a plain-text token or a JSON credential object                                                                  |
| `extra_headers`       | `map<string, string>` | None     | Additional HTTP headers sent with every request (values redacted, and higher-priority credentials suppress conflicting static auth headers) |
| `wire_hints`          | `table`               | `{}`     | Optional [`ProviderWireHints`][ProviderWireHints] wire-shaping booleans merged with dynamic `auth_plugin` hints                             |
| `extra_ca_certs`      | `path[]`              | None     | PEM CA certificate files used for TLS verification                                                                                          |
| `no_proxy`            | `boolean`             | `false`  | Disable system and environment HTTP proxies                                                                                                 |
| `timeout_ms`          | `integer`             | None     | Per-request HTTP timeout in milliseconds                                                                                                    |
| `max_retries`         | `integer`             | `4`      | Maximum number of retry attempts for transient HTTP or transport errors                                                                     |
| `retry_base_delay_ms` | `integer`             | `1000`   | Base backoff delay in milliseconds between retry attempts                                                                                   |

#### Credential Resolution Precedence

Provider credentials are resolved in the following order, trimming surrounding whitespace:

1. `api_key` (or `--api-key` from the CLI when no non-empty `api_key`, `api_key_file`, `auth_plugin`, or `auth_command` is set in config)
2. `api_key_file`
3. `auth_plugin` (dynamic `auth/resolve` via the named `provider_auth` plugin, where official auth plugins auto-enable when referenced and referenced auth plugins are hosted once per daemon)
4. `auth_command`
5. Wire fallback environment variable (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GEMINI_API_KEY`)

When `auth_plugin` supplies a `base_url`, explicit `config.base_url` still takes precedence (`config.base_url` > `auth_plugin` `base_url` > wire default). Example OpenAI subscription provider configuration (authenticate with `ox auth login openai-sub` or TUI `/login`, taking effect immediately on the next turn):

```toml title="config.toml"
[providers.openai-sub]
wire = "openai"
auth_plugin = "auth-openai"
```

If the key file is blank or `auth_command` exits successfully with blank output, `ox` tries the next source. The Google wire sends tokens from `auth_plugin` and `auth_command` as `Authorization: Bearer <token>` and API keys as `x-goog-api-key`.

#### `auth_command` JSON Payload, Caching, and Refresh

When `auth_command` stdout starts with `{`, it is parsed as a JSON object requiring at least one non-empty `token` or `headers` map (any other non-empty stdout is treated as a plain-text token):

- `token` (`string`, optional): Bearer or API token value.
- `headers` (`map<string, string>`, optional): Additional HTTP headers attached to requests.
- `expires_at` (`number` or `string`, optional): Expiration time as Unix epoch seconds or an RFC 3339 timestamp string.

Caching and precedence behavior:

- **Header precedence**: Resolved credential `headers` > `token` (omitted when `headers` already supplies an authentication header) > `extra_headers` > wire default headers. When a higher-priority credential supplies authentication, conflicting static authentication headers in `extra_headers` are suppressed. When neither `auth_plugin` nor `auth_command` is set and `extra_headers` already supplies an authentication header, static / environment credential resolution is skipped.
- **TTL caching**: `auth_command` credentials are cached per provider client and refreshed proactively once the clock reaches `expires_at - 60s`.
- **HTTP 401 refresh**: When a request authenticated by `auth_command` receives HTTP 401, the client refreshes the credential once and retries the request a single time.

### `[models.<name>]`

Each table under `[models.<name>]` binds a provider name to a wire-level model identifier.

| Field               | Type      | Default  | Description                                                                     |
| ------------------- | --------- | -------- | ------------------------------------------------------------------------------- |
| `provider`          | `string`  | Required | Key into `[providers.<name>]`                                                   |
| `model`             | `string`  | Required | Wire-level model identifier                                                     |
| `extends`           | `string`  | None     | Optional catalog model ID to inherit capabilities from (see [Models])           |
| `context_window`    | `integer` | None     | Optional input context window override in tokens                                |
| `max_output_tokens` | `integer` | None     | Default maximum output token cap                                                |
| `reasoning_effort`  | `string`  | None     | Default [reasoning effort]                                                      |
| `pricing`           | `table`   | None     | Optional per-model token pricing rates in USD per million tokens (see [Models]) |

Inline `extends`, `context_window`, and `pricing` overrides let you configure custom deployments or local models directly in `config.toml` without creating a separate `models.toml`:

```toml title="config.toml"
[models.corp-fast]
provider = "openai"
model = "corp/custom-deployment"
extends = "gemini-4-neon"
context_window = 500000
pricing = { input = 1.25, output = 5.0 }
```

### `[profiles]`

An optional table mapping user-defined profile names to either a model string shorthand (`fast = "gemini-fast"`) or a full `[profiles.<name>]` table. Profiles can also be defined as standalone `profiles/<name>.toml` or Markdown `profiles/<name>.md` files in package roots, the user configuration root, and trusted project `<workdir>/.ox/profiles/` directories.

| Field              | Type              | Default | Description                                                                                |
| ------------------ | ----------------- | ------- | ------------------------------------------------------------------------------------------ |
| `description`      | `string`          | None    | Short summary advertised in `invoke_subagent` when set                                     |
| `model`            | `string`          | None    | Model key or ID (defaults to `default_model` on the CLI or the parent model for subagents) |
| `reasoning_effort` | `string`          | None    | Default reasoning effort (same values as [`[models.<name>]`][models-section])              |
| `tools`            | `string[]` or CSV | None    | Tool allowlist (TOML array, YAML sequence, or CSV in Markdown frontmatter)                 |
| `read_only`        | `boolean`         | `false` | Keep only tools declaring `read_only: true`, with an exception for teammate messaging      |
| `max_turns`        | `integer` (`≥ 1`) | None    | Optional maximum model turn cap                                                            |
| `system_prompt`    | `string`          | None    | Optional system prompt (populated from the trimmed Markdown body in `profiles/<name>.md`)  |
| `skills`           | `string[]` or CSV | `[]`    | Skill names pinned at session start from the skill registry                                |

With configuration loaded, the CLI requires a `[models]` key. Without configuration, it uses the profile's model as a raw ID on the `google` wire. In either case, `--model` overrides the profile. Subagents also accept raw model IDs on the session's wire.

[Persistent teammates][teammate-tools] keep `send_message` and `list_peers` even if `tools` omits them. They can send messages even when `read_only` is true.

Both `--profile` and `invoke_subagent` report available profile names when a requested profile is missing. See [Models] and [Subagents] for catalog, profile discovery, and delegation details.

## Agent Behavior

### `[attachments]`

Optional multimodal attachment resolution settings controlling how non-text attachments are validated, passed through natively, or converted by plugins (see [`attachment/convert`][attachment-convert]).

| Field        | Type                  | Default    | Description                                                                                            |
| ------------ | --------------------- | ---------- | ------------------------------------------------------------------------------------------------------ |
| `policy`     | `string`              | `"auto"`   | Resolution policy: `"auto"`, `"native_only"`, `"plugin_first"`, or `"error"`                           |
| `max_bytes`  | `integer`             | `20971520` | Maximum payload size in bytes for native pass-through (default 20 MiB, above which inputs may convert) |
| `converters` | `map<string, string>` | `{}`       | Optional MIME media type or wildcard pattern (`"video/*"`) mapped to a configured plugin name override |

- `auto`: passes through natively when the model supports the media type and the payload fits within `max_bytes`, otherwise routes to a matching converter plugin or errors if none is available.
- `native_only`: passes through natively when supported and within `max_bytes`, without invoking converter plugins.
- `plugin_first`: tries a matching converter plugin first, falling back to native pass-through when supported and within `max_bytes`.
- `error`: rejects all non-text attachments with an error.

### `[compaction]`

Optional conversation compaction settings controlling automatic context window compaction and summarization prompts. See [Compaction] for trigger thresholds, cut-point rules, deterministic preservation, and plugin overrides.

| Field                   | Type      | Default  | Description                                                                                                                                                                                                    |
| ----------------------- | --------- | -------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `enabled`               | `boolean` | `true`   | Enable threshold-triggered automatic compaction when latest-turn context fill reaches the effective threshold (manual `/compact` remains available when `false`)                                               |
| `auto_compact_pct`      | `integer` | `80`     | Percentage of the model context window (`0..=100`) that triggers automatic compaction                                                                                                                          |
| `threshold_tokens`      | `integer` | `400000` | Maximum absolute token threshold for automatic compaction (`0` disables the ceiling)                                                                                                                           |
| `reserve_tokens`        | `integer` | `16384`  | Minimum token headroom reserved below the model context window                                                                                                                                                 |
| `keep_recent_tokens`    | `integer` | `20000`  | Approximate token budget of recent messages preserved verbatim during compaction                                                                                                                               |
| `max_attempts`          | `integer` | `3`      | Maximum attempts per threshold-triggered automatic compaction, including the first (`≥ 1`)                                                                                                                     |
| `idle_timeout_secs`     | `integer` | None     | Optional idle timeout in seconds for once-per-idle-window auto-compaction in the TUI (`0` disables, set above cache TTL)                                                                                       |
| `prompt`                | `string`  | None     | Optional inline summarization prompt overriding the built-in compaction template                                                                                                                               |
| `prompt_file`           | `path`    | None     | Optional path to a summarization prompt file overriding both `prompt` and the built-in default template (relative paths resolve against `cwd` only in trusted workspaces, while absolute paths always resolve) |
| `compact_prompt_append` | `string`  | None     | Optional instructions appended after the resolved compaction prompt (supports `{{default}}`, `{{cwd}}`, `{{model}}`)                                                                                           |

### `[sandbox]`

Optional OS-level sandbox policy enforced for `bash` subprocesses (macOS Seatbelt, Linux `bwrap` + Landlock + seccomp) and built-in file tools in `ox-plugin-tools`. Package roots cannot override `[sandbox]`. Run `ox doctor` to inspect the active host backend and effective policy.

| Field                | Type      | Default                                                                   | Description                                                                                                                                                                               |
| -------------------- | --------- | ------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `enabled`            | `boolean` | `true`                                                                    | Enable OS-level sandboxing for `bash` subprocesses and pass the resolved policy to `ox-plugin-tools`                                                                                      |
| `allow_network`      | `boolean` | `true`                                                                    | Permit outbound network access inside sandboxed subprocesses (`false` blocks non-Unix sockets via Seatbelt on macOS and `bwrap` + seccomp on Linux)                                       |
| `allow_tool_caches`  | `boolean` | `true`                                                                    | Add existing developer cache subdirectories (`XDG_CACHE_HOME`, Cargo registry / git, Go module cache, npm cache, macOS `Library/Caches`) to writable roots                                |
| `enforce_file_tools` | `boolean` | `true`                                                                    | Enforce `writable_roots`, `read_only_subpaths`, and `deny_read_paths` in built-in `read`, `write`, `edit`, `glob`, and `grep` tools                                                       |
| `linux_backend`      | `string`  | `"auto"`                                                                  | Linux backend selection: `"auto"` (prefer `bwrap` + Landlock, fall back to Landlock-only), `"landlock"` (disable `bwrap`), or `"bwrap"` (fail closed if `bwrap` is unavailable)           |
| `writable_paths`     | `path[]`  | `[]`                                                                      | Extra writable paths (absolute, `~/`-prefixed, `$XDG_*_HOME`-prefixed, or relative to `workdir`), appended alongside `workdir`, `/tmp`, `TMPDIR`, and verified Git worktree metadata dirs |
| `protected_subpaths` | `path[]`  | `[".git/hooks", ".git/config", ".ox"]`                                    | Subpaths kept read-only even when nested inside a writable root (linked Git worktrees also protect `.git`, `gitdir/{hooks,config}`, and `commondir/{hooks,config}`)                       |
| `deny_read_paths`    | `path[]`  | `["~/.ssh", "~/.gnupg", "~/.aws", "~/.config/gh", "~/.netrc", "~/.kube"]` | Sensitive paths blocked from both reads and writes                                                                                                                                        |

`writable_paths`, `protected_subpaths`, and `deny_read_paths` expand leading `~/` against `HOME` and leading `$XDG_DATA_HOME`, `$XDG_STATE_HOME`, `$XDG_CACHE_HOME`, and `$XDG_CONFIG_HOME` prefixes using standard XDG base directory resolution (ignoring relative XDG values and skipping entries whose base directory cannot be resolved). On Linux, directories listed in `writable_paths` must already exist on disk when the sandbox starts.

```toml title="config.toml"
[sandbox]
writable_paths = ["$XDG_DATA_HOME/agent-memory"]
```

## Extensions

### `[[hooks]]`

Each `[[hooks]]` entry defines an out-of-process command hook that runs on an agent lifecycle event. See [Command Hooks] for the full field schema, supported events, matcher rules, and error policies.

### `[[plugins]]`

Each `[[plugins]]` entry defines or overrides a stdio JSON-RPC 2.0 plugin process, folding entries with the same `name` in precedence order. See [Plugin Protocol] for the full field schema, [Official Plugins] for auto-enable rules and overrides, [MCP Plugin] for MCP server configuration, and [Guard Plugin] for guard rule configuration.

### `[mcp]` and `[guard]`

Top-level `[mcp]` and `[guard]` tables configure the official MCP and guard plugins directly inside `config.toml`, layering across package roots, `config.toml`, and `config.d/*.toml`.

- Any non-empty table auto-enables its plugin, and setting `enabled = false` opts out.
- An explicit `[[plugins]]` entry with the same plugin name overrides the top-level table.

```toml title="config.toml"
[mcp]
timeout_ms = 60000
startup_timeout_ms = 15000

[mcp.servers.docs]
url = "https://mcp.example.com/rpc"

[guard.file_edits]
enabled = true

[guard.auto_classifier]
enabled = true
profile = "fast"
```

## TUI

### `[tui]`

Optional declarative TUI settings and preset selection. See [TUI] for the field schema, built-in presets, and precedence order.

### `[statusline]`

Optional TUI statusline layout style, segment configuration, context usage thresholds, or external command replacement. See [Statusline] for the full field schema and JSON payload format.

### `[keybindings]`

Optional table mapping kebab-case TUI action names to one or more key chord or key sequence strings, or `[]` to unbind an action. Each configured action replaces all default bindings for that action. See [Customizing Keybindings] for action names and chord syntax.

## ACP

### `[acp]`

Optional frontend settings for `ox acp` (cannot be set by `package_roots`). See [ACP] for capability negotiation details.

| Field                       | Type      | Default | Description                                                                                         |
| --------------------------- | --------- | ------- | --------------------------------------------------------------------------------------------------- |
| `proxy_client_capabilities` | `boolean` | `true`  | Proxy `fs/*` and `terminal/*` tool calls through the ACP client when advertised during `initialize` |

## Daemon

### `[daemon]`

Optional settings for the local session host daemon (`ox daemon`, cannot be set by `package_roots`).

| Field                              | Type                | Default  | Description                                                                                                                   |
| ---------------------------------- | ------------------- | -------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `enabled`                          | `"auto" \| boolean` | `"auto"` | Route local `ox` / `ox chat` and `ox run` via daemon (`"auto"`), always route including `ox acp` (`true`), or never (`false`) |
| `socket_path`                      | `path`              | None     | Override the Unix domain socket path (defaults to `$XDG_RUNTIME_DIR/ox/daemon.sock` or `$XDG_STATE_HOME/ox/daemon.sock`)      |
| `idle_timeout_secs`                | `integer`           | `300`    | Seconds an auto-started daemon stays alive with zero attached clients, zero live sessions, and zero standing hooks            |
| `detached_permission_policy`       | `string`            | `"park"` | Handling for permission and elicitation prompts with zero interactive clients (`"park"` or `"deny"`)                          |
| `detached_permission_timeout_secs` | `integer`           | `300`    | Seconds to keep a parked detached prompt open before failing closed (`0` waits indefinitely)                                  |

Under `enabled = "auto"`, normal local `ox` / `ox chat` and `ox run` invocations auto-start and reuse the local daemon, which exits automatically after `idle_timeout_secs` of inactivity. Invocations stay standalone automatically when a standard CI variable from [`CI_ENV_VARS`][ci-env-vars] is set, for `ox acp`, when `--no-daemon` or `OX_NO_DAEMON=1` is set, or when a standalone-only per-invocation CLI override is passed. Standalone-only overrides are CLI `--config`, `--trust`, `--session-db`, `--no-session`, `--profile`, `--base-url`, `--api-key`, `--system`, and `--max-turns`. Setting `enabled = true` routes `ox` / `ox chat`, `ox run`, and `ox acp` through the daemon strictly and rejects those overrides, matching explicit `--daemon` or `ox run --detach`.

[ACP]: ../extensions/acp.md
[Agent Behavior]: #agent-behavior
[attachment-convert]: ../plugins/methods.md#attachmentconvert
[ci-env-vars]: ../../../crates/ox-sys/src/env.rs
[Command Hooks]: ../extensions/hooks.md#configuration
[Compaction]: compaction.md
[Customizing Keybindings]: ../tui/keybindings.md#customizing-keybindings
[Extensions]: #extensions
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[Logging]: cli.md#logging
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: models.md
[models-section]: #modelsname
[Official Plugins]: ../plugins/index.md
[OpenAI Auth Plugin]: ../../../plugins/ox-plugin-auth-openai/README.md
[Permissions]: permissions.md
[Plugin Protocol]: ../plugins/protocol.md#configuration
[Project Trust]: trust.md
[Provider Flags]: cli.md#provider-flags
[ProviderWireHints]: ../../../crates/ox-protocol/src/plugin/auth.rs
[reasoning effort]: models.md#reasoning-effort-clamping
[Schedule Plugin]: ../../../plugins/ox-plugin-schedule/README.md
[Sessions]: sessions.md
[Skills]: ../extensions/skills.md
[Stats Plugin]: ../../../plugins/ox-plugin-stats/README.md
[Statusline]: ../tui/statusline.md
[Statusline Plugin]: ../../../plugins/ox-plugin-statusline/README.md
[Subagents]: ../extensions/subagents.md
[System Prompt]: system-prompt.md
[teammate-tools]: ../extensions/subagents.md#depth-enforcement-and-tool-filtering
[Themes]: ../tui/themes.md
[TUI]: ../tui/tui.md
[tui-section]: #tui
