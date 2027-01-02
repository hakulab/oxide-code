# ox-plugin-guard

`ox-plugin-guard` is the official guard hooks plugin for `oxide-code`. It evaluates declarative TOML rules on lifecycle events using deterministic path, command, and MCP tool checks, single-shot model prompts, or multi-turn subagent checks, and can unlock `Auto` mode as a permission classifier. See [Command Hooks] for lifecycle events, blocking behavior, and `max_stop_blocks`.

## Building

```bash
cargo build --release -p ox-plugin-guard
nix build '.#ox-plugin-guard'
```

## Rule Evaluation

Standard `prompt` and `agent` rules expect a JSON verdict object returned as raw JSON or inside a fenced code block:

```json
{
  "ok": false,
  "reason": "Unit tests for the parser module are failing.",
  "systemMessage": "Optional guidance injected when ok is true.",
  "additionalContext": "Optional extra context appended when ok is true."
}
```

When `ok` is `false`, `ox-plugin-guard` stops evaluating remaining rules and blocks the event with `reason`. When `ok` is `true`, it accumulates `systemMessage` and `additionalContext` across matching rules in declaration order.

On `PermissionRequest` rules, evaluators return a three-way permission verdict (`"allow"`, `"deny"`, or `"ask"`) that short-circuits remaining rules. Legacy `ok: false` verdicts are also treated as `"deny"`:

```json
{
  "decision": "allow",
  "reason": "Routine workspace build command."
}
```

When a rule fails with an error, timeout, or malformed verdict, `ox-plugin-guard` logs a warning and applies `on_error`: `"block"` rejects the event, `"ask"` falls back to interactive confirmation (valid on `PermissionRequest` rules), and `"allow"` continues. Four consecutive failures per rule and session trip a circuit breaker that short-circuits subsequent evaluations for a 60-second cooldown before probing again and resetting on success or config reload.

## Configuration

`ox` auto-enables `ox-plugin-guard` under `name = "guard"` with `timeout_ms = 0` whenever the binary is installed, layering optional configuration files on top of built-in `default.toml` (Layer 0):

- `$XDG_CONFIG_HOME/ox/guard.toml` is passed via `--config` (Layer 1) when present, and trusted `<workdir>/.ox/guard.toml` is passed via `--overlay` (Layer 2 non-weakening) when present.
- A top-level `[guard]` table in `config.toml` merges as a Layer 1 override (set `enabled = false` inside `[guard]` to disable the plugin).
- Inline `[[plugins]]` entries for `name = "guard"` override `[guard]` and can set `enabled = false` to opt out.

To point to one or more custom config paths (layered in order):

```toml title="config.toml"
[[plugins]]
name = "guard"
command = [
  "ox-plugin-guard",
  "--config", "/path/to/global-guard.toml",
  "--overlay", "/path/to/project-guard.toml",
]
```

For single-file setups, configure guard rules and presets directly under `[guard]` in `config.toml` (explicit `[[plugins]]` entries for `name = "guard"` take precedence when both are present):

```toml title="config.toml"
[guard.file_edits]
ask_paths_append = ["**/prod/**"]

[guard.auto_classifier]
profile = "fast"

[[guard.rules]]
name = "guard-bash"
event = "PreToolUse"
matchers = ["bash"]
prompt = "Reject destructive shell commands: {{tool_input}}"
```

Inline `[[plugins]].config.rules` entries follow the same schema as `guard.toml` and are merged after `--config` during startup:

```toml title="config.toml"
[[plugins]]
name = "guard"

[[plugins.config.rules]]
name = "guard-bash"
event = "PreToolUse"
matchers = ["bash"]
prompt = "Reject destructive shell commands: {{tool_input}}"
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Configuration File

Declare rules in `guard.toml` as `[[rules]]` entries, in `config.toml` as `[[guard.rules]]`, or inline under `[[plugins]].config.rules`.

### Rule Schema

| Field              | Type       | Default        | Description                                                                                      |
| ------------------ | ---------- | -------------- | ------------------------------------------------------------------------------------------------ |
| `name`             | `string`   | None           | Identifier used in warning logs and error messages                                               |
| `event`            | `string`   | Required       | Lifecycle event name (see [Lifecycle Events])                                                    |
| `kind`             | `string`   | `"prompt"`     | Evaluation mode: `"prompt"` (single-shot completion) or `"agent"` (multi-turn subagent)          |
| `matchers`         | `string[]` | `[]`           | Exact names or glob patterns for `tool_name` on tool events or `wait_kind` on `PromptWait`       |
| `session_modes`    | `string[]` | `[]`           | Session mode filters (`"auto"`, `"plan"`, `"manual"`, `"yolo"`). Empty matches all modes         |
| `mutating_only`    | `boolean`  | `false`        | When `true`, skips tools declared read-only                                                      |
| `on_error`         | `string`   | `"allow"`      | Error policy (`"allow"`, `"block"`, or `"ask"` on `PermissionRequest` rules) applied on failures |
| `prompt`           | `string`   | Required       | Prompt template rendered with `{{field}}` placeholders from the hook payload                     |
| `system`           | `string`   | Default prompt | Optional system prompt override (supports `{{field}}` placeholders)                              |
| `profile`          | `string`   | None           | Named model profile from host `[profiles]` (mutually exclusive with `model`)                     |
| `model`            | `string`   | None           | Model key or wire model identifier override (mutually exclusive with `profile`)                  |
| `reasoning_effort` | `string`   | None           | Reasoning effort override (see [`reasoning_effort` levels][Configuration])                       |
| `max_tokens`       | `integer`  | None           | Maximum output token limit for `prompt` rules                                                    |
| `allowed_tools`    | `string[]` | None           | Tool allowlist for `agent` rules                                                                 |
| `max_turns`        | `integer`  | `10`           | Maximum turn cap for `agent` rules (must be at least `1`)                                        |
| `timeout_ms`       | `integer`  | None           | Per-rule timeout in milliseconds (`0` or omitted leaves execution unbounded)                     |

### Workspace File-Edit Policy (`[file_edits]`)

`[file_edits]` is enabled by default in Layer 0 `default.toml` to evaluate `PermissionRequest` hooks for `edit` and `write` deterministically with zero LLM latency in both `Manual` and `Auto` modes. Customize it in `guard.toml`, `[guard.file_edits]` in `config.toml`, or inline under `[[plugins]].config.file_edits`, or set `enabled = false` to opt out:

```toml title="guard.toml"
[file_edits]
# Set enabled = false to prompt on every workspace file edit.
ask_paths_append = ["**/prod/**"]
```

Path matching and precedence rules:

- **Target normalization**: Relative `edit` and `write` paths resolve against `cwd`, following symlinks (including dangling links) and resolving `..` segments before matching. In tool arguments, `~/notes` means `<cwd>/~/notes`.
- **Pattern syntax**: In `allow_paths`, `ask_paths`, and `deny_paths` (and their `*_append` variants), `$WORKSPACE` and `$WORKSPACE/...` expand to canonicalized `cwd`, `~` and `~/...` expand to `HOME`, relative paths resolve against `cwd`, leading `**/` patterns remain unanchored (use `$WORKSPACE/**/notes` for workspace-only matching), and `"*"` matches all paths.
- **Evaluation precedence**: `deny_paths` (`deny`, hard-rejecting immediately) → `ask_paths` (`ask`, requiring interactive confirmation or failing closed) → `allow_paths` (`allow`) → custom `[[rules]]` → `[auto_classifier]` → fallback `ask`.

| Field                | Type       | Default                                                            | Description                                                                                                    |
| -------------------- | ---------- | ------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------- |
| `enabled`            | `boolean`  | `true`                                                             | Enables deterministic `edit` / `write` evaluation                                                              |
| `session_modes`      | `string[]` | `["manual", "auto"]`                                               | Session modes covered (`"auto"`, `"plan"`, `"manual"`, `"yolo"`). Empty matches all modes                      |
| `allow_paths`        | `string[]` | `["$WORKSPACE"]`                                                   | Allowed roots or globs that return `allow` (`$WORKSPACE`, `$WORKSPACE/...`, explicit paths, `~/...`, or `"*"`) |
| `ask_paths`          | `string[]` | `["**/.git/hooks/**", "**/.git/config", "**/.ox/**", "~/.ssh/**"]` | Protected roots or globs that always return `ask` before `allow_paths` or `[auto_classifier]`                  |
| `deny_paths`         | `string[]` | `[]`                                                               | Hard-denied roots or globs that always return `deny` before `ask_paths`, `allow_paths`, or `[auto_classifier]` |
| `allow_paths_append` | `string[]` | `[]`                                                               | Extra allowed roots or globs appended to `allow_paths` without replacing the base list                         |
| `ask_paths_append`   | `string[]` | `[]`                                                               | Extra ask-protected roots or globs appended to `ask_paths` without replacing the base list                     |
| `deny_paths_append`  | `string[]` | `[]`                                                               | Extra hard-denied roots or globs appended to `deny_paths` without replacing the base list                      |

Configuration composes across these layers:

1. **Layer 0 (built-in `default.toml`)**: Ships the built-in default `[file_edits]` and `[auto_classifier]` values using the same TOML schema as `guard.toml`.

2. **Layer 1 (global `$XDG_CONFIG_HOME/ox/guard.toml` or `[guard]` in `config.toml`)**: Explicit `allow_paths`, `ask_paths`, and `deny_paths` replace Layer 0 defaults (for example, `ask_paths = []` clears the built-in ask list), while `*_append` fields extend them. Partial `[file_edits]` and `[auto_classifier]` overrides preserve Layer 0 `enabled = true` unless `enabled = false` is set explicitly.

3. **Layer 2 (trusted project `<workdir>/.ox/guard.toml`)**: Non-weakening overlay on top of global policy:

   - Composes `ask_paths_append`, `deny_paths_append`, `[commands]` `ask` / `deny` (and `*_append`), `[mcp]` `ask` / `deny` (and `*_append`), `[[rules]]`, and workspace-scoped `allow_paths_append`.
   - Ignores `enabled`, `session_modes`, `allow_paths`, `[commands].allow*`, `[mcp].allow*`, and `[auto_classifier]`, rejects out-of-workspace `allow_paths_append` entries (absolute paths, `~`, `*`, `..` segments, or symlinks escaping the workspace), and cannot weaken `ask` or `deny` lists.
   - Project `PermissionRequest` rules can tighten policy (`deny` or `ask`), while any `allow` verdict is ignored and project rules never unlock `Auto` mode.

### Shell Command Policy (`[commands]`)

`[commands]` evaluates `PermissionRequest` hooks for `bash` deterministically with zero LLM latency before custom `[[rules]]` or `[auto_classifier]`. Configure it in `guard.toml`, `[guard.commands]` in `config.toml`, or inline under `[[plugins]].config.commands`:

```toml title="guard.toml"
[commands]
allow = ["cargo test", "cargo clippy", "git status", "git diff*"]
ask = ["git push*"]
deny = ["rm -rf*"]
```

Pattern matching and compound command rules:

- **Prefix and glob syntax**: Entries without glob metacharacters (`*`, `?`, `[`, `{`) match as word-boundary prefixes (for example, `"cargo test"` matches `"cargo test --workspace"` but not `"cargo testing"`). Entries with glob metacharacters match the normalized command segment with `*` crossing `/`.
- **Compound commands**: Commands joined by `&&`, `||`, `;`, `|`, `|&`, or newlines are split outside quotes into segments. `deny` wins if any segment matches `deny`, `ask` wins if any segment matches `ask`, and `allow` applies only when every segment matches `allow` and none matches `deny` or `ask`.
- **Subshells, substitutions, and redirections**: Nested commands inside `$(...)`, backticks, `(...)`, `<(...)`, `>(...)`, `{ ... }`, and unquoted heredocs are inspected for `deny` and `ask`, while `allow` fails closed on subshells, substitutions, ANSI-C quoting (`$'...'`), heredocs, background `&`, and file-writing output redirections (pure fd-to-fd and fd-close redirections such as `2>&1` and `2>&-` remain eligible for `allow`). For `deny` and `ask`, leading `VAR=value` assignments, shell quoting / escapes, and executable directory prefixes are normalized so forms like `/bin/rm`, `\rm`, or `'rm'` cannot bypass rules, while `allow` matches the unstripped segment.
- **Evaluation precedence**: `deny` → `ask` → `allow` → custom `[[rules]]` → `[auto_classifier]` → fallback `ask`.

| Field           | Type       | Default              | Description                                                                               |
| --------------- | ---------- | -------------------- | ----------------------------------------------------------------------------------------- |
| `enabled`       | `boolean`  | `true`               | Enables deterministic `bash` evaluation when `[commands]` is configured                   |
| `session_modes` | `string[]` | `["manual", "auto"]` | Session modes covered (`"auto"`, `"plan"`, `"manual"`, `"yolo"`). Empty matches all modes |
| `allow`         | `string[]` | `[]`                 | Command prefixes or globs that return `allow` when every segment matches                  |
| `ask`           | `string[]` | `[]`                 | Command prefixes or globs that always return `ask` before `allow` or `[auto_classifier]`  |
| `deny`          | `string[]` | `[]`                 | Command prefixes or globs that always return `deny` before `ask`, `allow`, or classifiers |
| `allow_append`  | `string[]` | `[]`                 | Extra allowed command patterns appended to `allow` without replacing the base list        |
| `ask_append`    | `string[]` | `[]`                 | Extra ask-protected command patterns appended to `ask` without replacing the base list    |
| `deny_append`   | `string[]` | `[]`                 | Extra hard-denied command patterns appended to `deny` without replacing the base list     |

### MCP Tool Policy (`[mcp]`)

`[mcp]` evaluates `PermissionRequest` hooks for qualified MCP tools (`<server>__<tool>`) deterministically with zero LLM latency before custom `[[rules]]` or `[auto_classifier]`. Built-in tools such as `bash`, `edit`, and `write` are never matched even when `"*"` is configured:

```toml title="guard.toml"
[mcp]
allow = ["github:list_*", "docs__*"]
ask = ["github:create_*"]
deny = ["github:delete_*"]
```

Pattern matching and precedence rules:

- **Tool name matching**: Runtime MCP tools use `<server>__<tool>` (for example, `github__list_issues` or `mcp__github__list_prs`). Patterns accept glob syntax against the runtime tool name, and `<server>:<tool>` shorthand (when `__` is absent) normalizes to `<server>__<tool>`.
- **Evaluation precedence**: `deny` → `ask` → `allow` → custom `[[rules]]` → `[auto_classifier]` → fallback `ask`.

| Field           | Type       | Default              | Description                                                                               |
| --------------- | ---------- | -------------------- | ----------------------------------------------------------------------------------------- |
| `enabled`       | `boolean`  | `true`               | Enables deterministic MCP tool evaluation when `[mcp]` is configured                      |
| `session_modes` | `string[]` | `["manual", "auto"]` | Session modes covered (`"auto"`, `"plan"`, `"manual"`, `"yolo"`). Empty matches all modes |
| `allow`         | `string[]` | `[]`                 | MCP tool globs that return `allow`                                                        |
| `ask`           | `string[]` | `[]`                 | MCP tool globs that always return `ask` before `allow` or `[auto_classifier]`             |
| `deny`          | `string[]` | `[]`                 | MCP tool globs that always return `deny` before `ask`, `allow`, or `[auto_classifier]`    |
| `allow_append`  | `string[]` | `[]`                 | Extra allowed MCP tool globs appended to `allow` without replacing the base list          |
| `ask_append`    | `string[]` | `[]`                 | Extra ask-protected MCP tool globs appended to `ask` without replacing the base list      |
| `deny_append`   | `string[]` | `[]`                 | Extra hard-denied MCP tool globs appended to `deny` without replacing the base list       |

### Auto-Mode Classifier Preset (`[auto_classifier]`)

`[auto_classifier]` is enabled by default in Layer 0 `default.toml`, unlocking `Auto` mode out of the box. Customize it in global `guard.toml`, `[guard.auto_classifier]` in `config.toml`, or inline under `[[plugins]].config.auto_classifier` (omitting `enabled` preserves Layer 0 `enabled = true`, while `enabled = false` disables the classifier and returns to `Manual` mode while keeping `[file_edits]` active). Project overlays (`<workdir>/.ox/guard.toml`) cannot enable, disable, or override `[auto_classifier]`, so global configuration is always authoritative. When enabled, `ox-plugin-guard` expands it into a `PermissionRequest` rule for mutating tools in `Auto` mode, evaluated after any explicit `[[rules]]`.

The built-in prompt forwards the latest user-authored prompt inside `<user_intent>` before `<tool_call>` (neutralizing `<user_intent>` and `<tool_call>` tags inside interpolated fields) so the classifier evaluates mutating tool calls against user intent and returns a decisive `allow` or `deny` verdict. A `deny` verdict returns its concise reason to the agent without opening a blocking confirmation modal, reserving interactive `ask` confirmation for Stage 1 deterministic `ask` rules (`[file_edits]`, `[commands]`, `[mcp]`), custom `PermissionRequest` rules, and classifier errors or timeouts (`on_error = "ask"`).

To customize the classifier policy declaratively without rewriting the full system prompt, set `environment`, `allow`, and `soft_deny`, where `soft_deny` configures the `## Deny` policy bullets. Inside `allow` and `soft_deny`, the literal `"$defaults"` expands in place to the built-in default rules. Raw `system` overrides are mutually exclusive with `environment`, `allow`, and `soft_deny`.

```toml title="guard.toml"
[auto_classifier]
# Enabled by default. Set enabled = false to disable Auto-mode classification.
# Or set model = "<models-key>" using a [models.<key>] alias (mutually exclusive with profile).
profile = "fast"
# Optional declarative policy composition (mutually exclusive with `system`):
# environment = ["Local development workstation with isolated Docker daemon."]
# allow = ["$defaults", "Running local docker compose commands."]
# soft_deny = ["$defaults", "Any command targeting production clusters."]
# Optional overrides (values below are the defaults):
# reasoning_effort = "low"
# max_tokens = 4096
# timeout_ms = 30000
# on_error = "ask"          # "ask", "block", or "allow"
# system = "..."
# prompt = "..."
```

For `profile = "fast"`, define a matching profile in `config.toml`. This example assumes you have already configured the `[models.mini]` alias (see [Configuration]).

```toml title="config.toml"
[profiles.fast]
model = "mini"
reasoning_effort = "low"
```

You can also set `model` directly to a configured alias. The alias selects its configured provider even if the session switches providers. An unrecognized `model` is sent as a raw wire model ID to the session's current provider.

Any global explicit `PermissionRequest` rule covering `auto` mode (`session_modes` empty or containing `"auto"`), or another deterministic rule-based classifier plugin, also unlocks `Auto` mode.

### Template Placeholders

`prompt` and `system` support single-pass `{{field}}` expansion from the hook payload (see [Stdin Payload] for full field semantics). Missing recognized fields expand to an empty string, while unrecognized `{{...}}` sequences remain literal.

| Category    | Placeholders                                                                                              |
| ----------- | --------------------------------------------------------------------------------------------------------- |
| Session     | `event`, `cwd`, `trusted`, `session_id`, `session_mode`, `prompt`, `wait_kind`                            |
| Tool        | `tool_name`, `tool_input`, `tool_read_only`, `tool_output`, `tool_is_error`, `reason`, `permission_stage` |
| Turn / Stop | `turn`, `last_assistant_message`, `stop_block_count`, `trigger`, `custom_instructions`                    |
| Metrics     | `model`, `provider`, `usage`, `duration_ms`, `ttft_ms`, `is_error`, `is_subagent`, `agent_profile`        |

### Prompt Rule Example

```toml title="guard.toml"
[[rules]]
name = "guard-destructive-bash"
event = "PreToolUse"
kind = "prompt"
matchers = ["bash"]
on_error = "block"
profile = "fast"
reasoning_effort = "low"
max_tokens = 256
prompt = """
Inspect the shell command below and reject destructive operations
(such as force pushes or recursive deletes outside the project):
cwd: {{cwd}}
tool_input: {{tool_input}}
"""
```

### Agent Rule Example

```toml title="guard.toml"
[[rules]]
name = "verify-completion"
event = "Stop"
kind = "agent"
on_error = "allow"
profile = "verifier"
allowed_tools = ["read", "bash"]
max_turns = 5
prompt = """
Verify that the assistant's final response accurately reflects the
repository state and that relevant tests pass.
Final response:
{{last_assistant_message}}
"""
```

## CLI Flags

| Flag              | Value  | Description                                                                    |
| ----------------- | ------ | ------------------------------------------------------------------------------ |
| `-c`, `--config`  | `PATH` | Load global (Layer 1) TOML guard config files onto `default.toml` (repeatable) |
| `-o`, `--overlay` | `PATH` | Load project (Layer 2) non-weakening TOML guard overlay files (repeatable)     |
| `-V`, `--version` | None   | Print the plugin name and version, then exit                                   |

## Protocol Behavior

- **`initialize`**:

  - **Config loading**: Rebuilds idempotently from the startup Layer 0 / 1 base (`default.toml` plus `--config <path>` files), merges inline `config.rules`, `config.file_edits`, `config.commands`, `config.mcp`, and `config.auto_classifier` as Layer 1 overrides, applies `--overlay <path>` files as Layer 2 non-weakening overlays, validates the result, and resets the circuit breaker. Invalid payloads return `-32602` without altering the active configuration.
  - **Capabilities**: Advertises `capabilities.cancellation = true` and sets `capabilities.permission_classifier = true` whenever `[auto_classifier]` is enabled or any global `PermissionRequest` rule covers `auto` mode (`[file_edits]`, `[commands]`, and `[mcp]` alone do not advertise `permission_classifier`).
  - **Subscriptions**: Returns a plugin manifest named `"ox-plugin-guard"` with a `policy`-stage `PermissionRequest` subscription covering active deterministic policies (`edit`, `write`, `bash`, `*__*`), a separate `classifier`-stage `PermissionRequest` subscription for `PermissionRequest` `[[rules]]` and `[auto_classifier]`, and at most one aggregated subscription per other lifecycle event.
  - **Diagnostics**: Includes a `"policy"` entry in `diagnostics` summarizing active and disabled `[file_edits]`, `[commands]`, `[mcp]`, `[[rules]]`, and `[auto_classifier]` rules in evaluation order along with any Layer 2 `--overlay` warnings (surfaced by `ox doctor` under `plugin:guard:policy`).

- **`hook/invoke`**: Dispatches concurrently over bidirectional NDJSON multiplexing with per-request `$/cancelRequest` cancellation (returning `-32800` without tripping the circuit breaker):

  - **Stage routing**: On `PermissionRequest`, `permission_stage = "policy"` evaluates only deterministic `[file_edits]`, `[commands]`, and `[mcp]` rules, `"classifier"` evaluates only `[[rules]]` and `[auto_classifier]`, and an omitted stage evaluates both in order.
  - **Short-circuiting**: Stops on the first block or decisive permission verdict (`allow`, `deny`, or `ask`). `allow` verdicts from Layer 2 project overlay rules are logged via `host/log` and ignored so remaining global rules and `[auto_classifier]` still run.
  - **Evaluator callbacks**: Delegates `prompt` rules to `host/complete`, `agent` rules to `host/invoke_tool` (`invoke_subagent`, where read-only `allowed_tools` or a read-only `profile` runs without prompting across `Plan`, `Manual`, `Auto`, and headless modes), and warnings to `host/log`, returning a [hook result][Plugin Methods].

- **`shutdown`**: Cancels and drains in-flight `hook/invoke` tasks, replies `{}`, and exits cleanly.

[Command Hooks]: ../../docs/reference/extensions/hooks.md
[Configuration]: ../../docs/reference/core/configuration.md#modelsname
[Lifecycle Events]: ../../docs/reference/extensions/hooks.md#lifecycle-events
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Methods]: ../../docs/reference/plugins/methods.md#hookinvoke
[Stdin Payload]: ../../docs/reference/extensions/hooks.md#stdin-payload
