# ox-plugin-guard

`ox-plugin-guard` is the official declarative guard hooks plugin for `oxide-code`. It implements `hook/invoke` over the [Plugin Methods] protocol to evaluate TOML `[[rules]]` on subscribed lifecycle events, delegating single-shot `prompt` checks to `host/complete` and multi-turn `agent` checks to `host/invoke_tool` (`invoke_subagent`). See [Command Hooks] for lifecycle events, blocking semantics, and `max_stop_blocks`.

## Building

```bash
cargo build --release -p ox-plugin-guard
nix build '.#ox-plugin-guard'
```

## Rule Evaluation

Both `prompt` and `agent` rules expect a JSON verdict object returned as raw JSON or inside a fenced code block:

```json
{
  "ok": false,
  "reason": "Unit tests for the parser module are failing.",
  "systemMessage": "Optional guidance injected when ok is true.",
  "additionalContext": "Optional extra context appended when ok is true."
}
```

- When `ok` is `false`, `ox-plugin-guard` short-circuits remaining rules and returns `block: true` with `reason`.
- When `ok` is `true`, `ox-plugin-guard` accumulates `systemMessage` and `additionalContext` across matching rules in declaration order.
- On `PermissionRequest` rules, evaluators return a three-way permission verdict (`{"decision": "allow" | "deny" | "ask", "reason": "..."}`), which emits `hookSpecificOutput.permissionDecision` and short-circuits remaining rules. Legacy `{"ok": false, "reason": "..."}` responses are also accepted as `"deny"`.
- When a rule fails with an RPC error, timeout, tool error, or malformed verdict, `ox-plugin-guard` emits a `warn` log via `host/log` and blocks (`on_error = "block"`), degrades to interactive confirmation (`on_error = "ask"`, valid on `PermissionRequest` rules), or continues (`on_error = "allow"`).

## Configuration

`ox` auto-enables `ox-plugin-guard` under `name = "guard"` with `timeout_ms = 0` when the binary is installed and any of the following applies:

- A `guard.toml` file exists in `$XDG_CONFIG_HOME/ox/guard.toml` or a trusted `<workdir>/.ox/guard.toml`. When both exist in a trusted workspace, `ox` passes both `--config` flags in order so `<workdir>/.ox/guard.toml` layers onto `$XDG_CONFIG_HOME/ox/guard.toml`.
- A top-level `[guard]` table is present in `config.toml` (set `enabled = false` inside `[guard]` to opt out).
- Inline `[[plugins]]` configuration sets `config` or `enabled = true` for `name = "guard"`.

To point to one or more custom config paths (layered in order):

```toml
[[plugins]]
name = "guard"
command = [
  "ox-plugin-guard",
  "--config", "/path/to/global-guard.toml",
  "--config", "/path/to/project-guard.toml",
]
```

For single-file setups, configure guard rules and presets directly under `[guard]` in `config.toml` (explicit `[[plugins]]` entries for `name = "guard"` take precedence when both are present):

```toml
[guard.file_edits]
enabled = true

[guard.auto_classifier]
enabled = true
profile = "fast"

[[guard.rules]]
name = "guard-bash"
event = "PreToolUse"
matchers = ["bash"]
prompt = "Reject destructive shell commands: {{tool_input}}"
```

Inline `[[plugins]].config.rules` entries follow the same schema as `guard.toml` and are merged after `--config` during `initialize`:

```toml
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
| `kind`             | `string`   | `"prompt"`     | Evaluation mode: `"prompt"` (`host/complete`) or `"agent"` (`invoke_subagent`)                   |
| `matchers`         | `string[]` | `[]`           | Tool name filters using exact names or `globset` globs                                           |
| `session_modes`    | `string[]` | `[]`           | Session mode filters (`"auto"`, `"plan"`, `"manual"`, `"yolo"`). Empty matches all modes         |
| `mutating_only`    | `boolean`  | `false`        | When `true`, skips tools declared read-only (`tool_read_only == true`)                           |
| `on_error`         | `string`   | `"allow"`      | Error policy (`"allow"`, `"block"`, or `"ask"` on `PermissionRequest` rules) applied on failures |
| `prompt`           | `string`   | Required       | Prompt template rendered with `{{field}}` placeholders from `HookInput`                          |
| `system`           | `string`   | Default prompt | Optional system prompt override (supports `{{field}}` placeholders)                              |
| `profile`          | `string`   | None           | Named model profile from host `[profiles]` (mutually exclusive with `model`)                     |
| `model`            | `string`   | None           | Model key or wire model identifier override (mutually exclusive with `profile`)                  |
| `reasoning_effort` | `string`   | None           | Reasoning effort override (see [`reasoning_effort` levels][Configuration])                       |
| `max_tokens`       | `integer`  | None           | Maximum output token limit for `prompt` rules                                                    |
| `allowed_tools`    | `string[]` | None           | Tool allowlist for `agent` rules                                                                 |
| `max_turns`        | `integer`  | `5`            | Maximum turn cap for `agent` rules (must be at least `1`)                                        |
| `timeout_ms`       | `integer`  | None           | Per-rule timeout in milliseconds (`0` or omitted leaves execution unbounded)                     |

### Workspace File-Edit Policy (`[file_edits]`)

Enable `[file_edits]` in `guard.toml`, `[guard.file_edits]` in `config.toml`, or inline under `[[plugins]].config.file_edits` to evaluate `PermissionRequest` hooks for `edit` and `write` deterministically with zero LLM latency:

```toml
[file_edits]
enabled = true
```

Target paths are resolved against `cwd`, expanded for `~/`, and canonicalized across symlinks (including broken symlinks) and `..` segments before matching. Precedence is `deny_paths` (returns `ask` so the user confirms sensitive edits) → `allow_paths` (returns `allow`) → custom `[[rules]]` → `[auto_classifier]` → fallback `ask`.

| Field                | Type       | Default                                          | Description                                                                                   |
| -------------------- | ---------- | ------------------------------------------------ | --------------------------------------------------------------------------------------------- |
| `enabled`            | `boolean`  | `false`                                          | Enables deterministic `edit` / `write` evaluation                                             |
| `session_modes`      | `string[]` | `["manual", "auto"]`                             | Session modes covered (`"auto"`, `"plan"`, `"manual"`, `"yolo"`). Empty matches all modes     |
| `allow_paths`        | `string[]` | `["$WORKSPACE"]`                                 | Allowed roots or globs (`$WORKSPACE`, explicit paths, `~/...`, or `"*"` for all paths)        |
| `deny_paths`         | `string[]` | `["**/.git/hooks/**", "**/.ox/**", "~/.ssh/**"]` | Protected roots or globs that always return `ask` before `allow_paths` or `[auto_classifier]` |
| `allow_paths_append` | `string[]` | `[]`                                             | Extra allowed roots or globs appended to `allow_paths` without replacing defaults             |
| `deny_paths_append`  | `string[]` | `[]`                                             | Extra protected roots or globs appended to `deny_paths` without replacing defaults            |

When layering trusted `<workdir>/.ox/guard.toml` onto global `$XDG_CONFIG_HOME/ox/guard.toml`, project `allow_paths_append`, `deny_paths_append`, and `[[rules]]` compose cleanly onto the global baseline, while global effective `deny_paths` are always preserved so a project config can only extend (never weaken or remove) them.

### Auto-Mode Classifier Preset (`[auto_classifier]`)

Enable the built-in `[auto_classifier]` preset in `guard.toml`, `[guard.auto_classifier]` in `config.toml`, or inline under `[[plugins]].config.auto_classifier` to unlock `SessionMode::Auto` with a fast small-model classifier:

```toml
[auto_classifier]
enabled = true
profile = "fast"
```

When `enabled = true`, `ox-plugin-guard` expands `[auto_classifier]` during `initialize` into a curated `PermissionRequest` rule appended after explicit `[[rules]]` entries, with defaults `session_modes = ["auto"]`, `mutating_only = true`, `on_error = "ask"`, `reasoning_effort = "low"`, `max_tokens = 1024`, and `timeout_ms = 15000`. Optional overrides accepted in `[auto_classifier]`: `profile` (or `model`), `reasoning_effort`, `max_tokens`, `timeout_ms`, `on_error`, `system`, and `prompt`.

Pair `profile = "fast"` with a fast model profile in `config.toml` (or specify `model = "<fast-model-id>"` directly):

```toml
[profiles.fast]
model = "haiku"
reasoning_effort = "low"
```

Any explicit `PermissionRequest` rule that covers `auto` mode (`session_modes` empty or containing `"auto"`), or another deterministic rule-based allow / deny list classifier plugin, also unlocks `SessionMode::Auto`.

### Template Placeholders

`prompt` and `system` support single-pass `{{field}}` expansion from the `HookInput` JSON payload (`event`, `cwd`, `trusted`, `session_id`, `session_mode`, `prompt`, `tool_name`, `tool_input`, `tool_read_only`, `tool_output`, `tool_is_error`, `reason`, `trigger`, `custom_instructions`, `turn`, `last_assistant_message`, `stop_block_count`, `wait_kind`, `model`, `provider`, `usage`, `duration_ms`, `ttft_ms`, and `is_error`). Missing recognized fields expand to an empty string, while unrecognized `{{...}}` sequences remain literal.

### Prompt Rule Example

```toml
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
Inspect the shell command below and reject destructive operations (such as force pushes or recursive deletes outside the project):
cwd: {{cwd}}
tool_input: {{tool_input}}
"""
```

### Agent Rule Example

```toml
[[rules]]
name = "verify-completion"
event = "Stop"
kind = "agent"
on_error = "allow"
profile = "verifier"
allowed_tools = ["read", "bash"]
max_turns = 5
prompt = """
Verify that the assistant's final response accurately reflects the repository state and that relevant tests pass.
Final response:
{{last_assistant_message}}
"""
```

## CLI Flags

| Flag              | Value  | Description                                                    |
| ----------------- | ------ | -------------------------------------------------------------- |
| `-c`, `--config`  | `PATH` | Load rules from a TOML guard config file (repeatable, layered) |
| `-V`, `--version` | None   | Print the plugin name and version, then exit                   |

## Protocol Behavior

- **`initialize`**: Loads and layers `--config <path>` files in order, merges any inline `config.rules`, `config.file_edits`, and `config.auto_classifier`, validates the result, and returns a `PluginManifest` named `"ox-plugin-guard"` with `capabilities.permission_classifier = true` whenever `[file_edits]` is enabled and covers `auto` mode, `[auto_classifier]` is enabled, or any `PermissionRequest` rule covering `auto` mode (`session_modes` empty or containing `"auto"`) is configured, along with at most one aggregated `PluginHookSubscription` per `HookEvent`.
- **`hook/invoke`**: Evaluates `[file_edits]` first on `PermissionRequest` hooks for `edit` and `write`, then matching `[[rules]]` and `[auto_classifier]` in declaration order, short-circuiting on the first block or permission decision (`allow` / `deny` / `ask`) and returning a [`PluginHookResult`][Plugin Methods].
- **`shutdown`**: Replies `{}` and exits cleanly.

[Command Hooks]: ../../docs/reference/extensions/hooks.md
[Configuration]: ../../docs/reference/core/configuration.md#modelsname
[Lifecycle Events]: ../../docs/reference/extensions/hooks.md#lifecycle-events
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Methods]: ../../docs/reference/plugins/methods.md#hookinvoke
