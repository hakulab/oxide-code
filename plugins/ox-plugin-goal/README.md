# ox-plugin-goal

`ox-plugin-goal` is the official autonomous goal loop and completeness gate plugin for `oxide-code`. It provides the `/goal` slash command, deferred model tools (`goal_status`, `goal_update`, `goal_report`), per-session `TurnEnd` cost tracking, and a `Stop` hook verifier supporting both multi-round overnight / 24-hour goal loops and an opt-in single-turn completeness gate.

## Building

```bash
cargo build --release -p ox-plugin-goal
nix build '.#ox-plugin-goal'
```

## Configuration

`ox` auto-enables `ox-plugin-goal` under `name = "goal"` with `timeout_ms = 0` when the binary is installed and any of the following applies:

- A `goal.toml` file exists in `$XDG_CONFIG_HOME/ox/goal.toml` or a trusted `<workdir>/.ox/goal.toml`. `ox` passes `$XDG_CONFIG_HOME/ox/goal.toml` via `--config` and trusted `<workdir>/.ox/goal.toml` via `--overlay`.
- Inline `[[plugins]]` configuration sets `config` or `enabled = true` for `name = "goal"`.

```toml title="goal.toml"
max_rounds = 50
max_duration_secs = 86400
max_cost_usd = 10.0
verifier_profile = "fast"
cooldown_secs = 5
max_backoff_secs = 300

[completeness_gate]
enabled = true
profile = "fast"
max_stop_blocks = 3
```

### Top-Level Fields

| Field                       | Type      | Default  | Description                                                                        |
| --------------------------- | --------- | -------- | ---------------------------------------------------------------------------------- |
| `max_rounds`                | `integer` | `50`     | Default maximum verification rounds per goal run                                   |
| `max_duration_secs`         | `integer` | `86400`  | Default maximum wall-clock duration in seconds (24 hours)                          |
| `max_cost_usd`              | `number`  | None     | Optional default cumulative session spend cap in USD                               |
| `verifier_model`            | `string`  | None     | Verifier model key or wire ID (mutually exclusive with `verifier_profile`)         |
| `verifier_profile`          | `string`  | None     | Host `[profiles]` name for the verifier (mutually exclusive with `verifier_model`) |
| `verifier_reasoning_effort` | `string`  | None     | Optional reasoning effort override for goal verifier calls                         |
| `verifier_max_tokens`       | `integer` | None     | Optional maximum output tokens for goal verifier calls                             |
| `verifier_timeout_ms`       | `integer` | None     | Optional wall-clock timeout in milliseconds for goal verifier calls                |
| `verifier_prompt`           | `string`  | None     | Optional extra instructions appended to the built-in goal verifier prompt          |
| `verifier_system`           | `string`  | Built-in | Optional custom system prompt for the goal verifier                                |
| `cooldown_secs`             | `integer` | `5`      | Base cooldown delay in seconds before invoking the verifier on `Stop`              |
| `max_backoff_secs`          | `integer` | `300`    | Upper bound in seconds for exponential backoff after consecutive verifier errors   |
| `state_dir`                 | `string`  | XDG      | Optional override for per-session state directory (`$XDG_STATE_HOME/ox/goals`)     |

### Completeness Gate (`[completeness_gate]`)

When no active goal is set for the current session and `[completeness_gate]` is enabled, `ox-plugin-goal` evaluates `HookInput.prompt`, `recent_messages`, and `last_assistant_message` on `Stop` to verify that the assistant fulfilled the user's latest request.

| Field              | Type      | Default  | Description                                                                  |
| ------------------ | --------- | -------- | ---------------------------------------------------------------------------- |
| `enabled`          | `boolean` | `false`  | Enables single-turn completeness verification when no session goal is active |
| `profile`          | `string`  | None     | Host `[profiles]` name (mutually exclusive with `model`)                     |
| `model`            | `string`  | None     | Model key or wire ID (mutually exclusive with `profile`)                     |
| `reasoning_effort` | `string`  | None     | Optional reasoning effort override                                           |
| `max_tokens`       | `integer` | None     | Optional maximum output tokens                                               |
| `timeout_ms`       | `integer` | None     | Optional wall-clock timeout in milliseconds                                  |
| `max_stop_blocks`  | `integer` | `3`      | Maximum `Stop` blocks per run before allowing stop                           |
| `prompt`           | `string`  | None     | Optional extra instructions appended to the built-in completeness prompt     |
| `system`           | `string`  | Built-in | Optional custom system prompt                                                |

## Commands and Tools

- **`/goal`**: `/goal [status | pause | resume | clear | <objective> [--max-rounds N] [--max-hours H] [--max-cost USD]]`
- **Deferred model tools**: `goal_status` (read-only), `goal_update` (record progress notes), and `goal_report` (mark `completed`, `blocked`, or `impossible`).

## State and Protocol Behavior

- **State persistence**: Stores per-session JSON atomically with `0600` permissions at `$XDG_STATE_HOME/ox/goals/<session_id>.json` after validating `session_id` against path traversal.
- **4-state verdicts**: Parses `completed`, `continue`, `blocked`, and `impossible` JSON verdicts from `host/complete`. Terminates immediately on `completed`, `blocked`, or `impossible`, and blocks `Stop` with `next_step` on `continue`.
- **Standing state and notices**: Advertises `capabilities.standing_hooks = true` and `capabilities.cancellation = true`, updates `host/notice` (`PluginNoticeSeverity::Accent` with `started_at_ms`) and `host/standing_state` while a goal is active, and clears both when paused, cleared, or terminated.
- **Cancellation**: Honors `$/cancelRequest` during cooldown backoff sleeps and in-flight `host/complete` calls, replying with JSON-RPC error `-32800`.

See [Official Plugins] for auto-enablement and override configuration.

[Official Plugins]: ../../docs/reference/plugins/index.md
