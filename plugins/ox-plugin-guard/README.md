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
- When a rule fails with an RPC error, timeout, tool error, or malformed verdict, `ox-plugin-guard` emits a `warn` log via `host/log` and either blocks (`on_error = "block"`) or continues (`on_error = "allow"`).

## Configuration

`ox` auto-enables `ox-plugin-guard` under `name = "guard"` with `timeout_ms = 0` when the binary is installed and any of the following applies:

- A `guard.toml` file exists in a trusted `<workdir>/.ox/guard.toml` or `$XDG_CONFIG_HOME/ox/guard.toml` (project config takes precedence over user config).
- Inline `[[plugins]]` configuration sets `config` or `enabled = true` for `name = "guard"`.

To point to a custom config path:

```toml
[[plugins]]
name = "guard"
command = ["ox-plugin-guard", "--config", "/path/to/guard.toml"]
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

Declare rules in `guard.toml` as `[[rules]]` entries (or inline under `[[plugins]].config.rules`).

### Rule Schema

| Field              | Type       | Default        | Description                                                                     |
| ------------------ | ---------- | -------------- | ------------------------------------------------------------------------------- |
| `name`             | `string`   | None           | Identifier used in warning logs and error messages                              |
| `event`            | `string`   | Required       | Lifecycle event name (see [Lifecycle Events])                                   |
| `kind`             | `string`   | `"prompt"`     | Evaluation mode: `"prompt"` (`host/complete`) or `"agent"` (`invoke_subagent`)  |
| `matchers`         | `string[]` | `[]`           | Tool name filters using exact names or `globset` globs                          |
| `on_error`         | `string`   | `"allow"`      | Error policy (`"allow"` or `"block"`) applied on RPC, timeout, or parse errors  |
| `prompt`           | `string`   | Required       | Prompt template rendered with `{{field}}` placeholders from `HookInput`         |
| `system`           | `string`   | Default prompt | Optional system prompt override (supports `{{field}}` placeholders)             |
| `profile`          | `string`   | None           | Named model profile from host `[profiles]` (mutually exclusive with `model`)    |
| `model`            | `string`   | None           | Model key or wire model identifier override (mutually exclusive with `profile`) |
| `reasoning_effort` | `string`   | None           | Reasoning effort override (see [`reasoning_effort` levels][Configuration])      |
| `max_tokens`       | `integer`  | None           | Maximum output token limit for `prompt` rules                                   |
| `allowed_tools`    | `string[]` | None           | Tool allowlist for `agent` rules                                                |
| `max_turns`        | `integer`  | `5`            | Maximum turn cap for `agent` rules (must be at least `1`)                       |
| `timeout_ms`       | `integer`  | None           | Per-rule timeout in milliseconds (`0` or omitted leaves execution unbounded)    |

### Template Placeholders

`prompt` and `system` support single-pass `{{field}}` expansion from the `HookInput` JSON payload (`event`, `cwd`, `trusted`, `session_id`, `prompt`, `tool_name`, `tool_input`, `tool_output`, `tool_is_error`, `reason`, `trigger`, `custom_instructions`, `turn`, `last_assistant_message`, `stop_block_count`, `wait_kind`, `model`, `provider`, `usage`, `duration_ms`, `ttft_ms`, and `is_error`). Missing recognized fields expand to an empty string, while unrecognized `{{...}}` sequences remain literal.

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

| Flag              | Value  | Description                                  |
| ----------------- | ------ | -------------------------------------------- |
| `-c`, `--config`  | `PATH` | Load rules from a TOML guard config file     |
| `-V`, `--version` | None   | Print the plugin name and version, then exit |

## Protocol Behavior

- **`initialize`**: Merges rules loaded from `--config <path>` with any inline `config.rules`, validates all rules, and returns a `PluginManifest` named `"ox-plugin-guard"` with at most one aggregated `PluginHookSubscription` per `HookEvent`.
- **`hook/invoke`**: Evaluates matching rules in declaration order, short-circuiting on the first block and returning a [`PluginHookResult`][Plugin Methods].
- **`shutdown`**: Replies `{}` and exits cleanly.

[Command Hooks]: ../../docs/reference/extensions/hooks.md
[Configuration]: ../../docs/reference/core/configuration.md#modelsname
[Lifecycle Events]: ../../docs/reference/extensions/hooks.md#lifecycle-events
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Methods]: ../../docs/reference/plugins/methods.md#hookinvoke
