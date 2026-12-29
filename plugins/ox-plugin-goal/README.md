# ox-plugin-goal

`ox-plugin-goal` is the official autonomous goal loop and completeness gate plugin for `oxide-code`. It provides the `/goal` slash command, deferred model tools for goal tracking, per-session `TurnEnd` cost accounting, and a `Stop` hook verifier supporting both multi-round overnight / 24-hour goal loops and an opt-in single-turn completeness gate.

## Building

```bash
cargo build --release -p ox-plugin-goal
nix build '.#ox-plugin-goal'
```

## Configuration

`ox` auto-enables `ox-plugin-goal` under `name = "goal"` with `timeout_ms = 0` whenever the binary is installed. The plugin stays idle until `/goal <objective>` is invoked or `[completeness_gate]` is enabled. Set `enabled = false` under `[[plugins]]` to opt out.

Optional configuration sources are layered automatically when present:

- `$XDG_CONFIG_HOME/ox/goal.toml` is passed via `--config` (Layer 1).
- Trusted `<workdir>/.ox/goal.toml` is passed via `--overlay` (Layer 2).
- Inline `[[plugins]].config` for `name = "goal"` merges into Layer 1.

Configuration composes in order:

1. **Layer 1 (global `--config` files and inline `[[plugins]].config`)**: Later values override earlier ones.
2. **Layer 2 (project `--overlay` files)**: Can override verifier and completeness-gate settings, clamps `max_rounds`, `max_duration_secs`, and `max_cost_usd` so project overlays only tighten global budget caps, and ignores `state_dir`.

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

| Field                       | Type      | Default  | Description                                                                            |
| --------------------------- | --------- | -------- | -------------------------------------------------------------------------------------- |
| `max_rounds`                | `integer` | None     | Optional default maximum verification rounds per goal run (unlimited when omitted)     |
| `max_duration_secs`         | `integer` | None     | Optional default maximum wall-clock duration in seconds (unlimited when omitted)       |
| `max_cost_usd`              | `number`  | None     | Optional default cumulative session spend cap in USD                                   |
| `verifier_model`            | `string`  | None     | Verifier model key or wire ID (mutually exclusive with `verifier_profile`)             |
| `verifier_profile`          | `string`  | None     | Host `[profiles]` name for the verifier (mutually exclusive with `verifier_model`)     |
| `verifier_reasoning_effort` | `string`  | None     | Optional reasoning effort override for goal verifier calls                             |
| `verifier_max_tokens`       | `integer` | None     | Optional maximum output tokens for goal verifier calls                                 |
| `verifier_timeout_ms`       | `integer` | None     | Optional wall-clock timeout in milliseconds for goal verifier calls                    |
| `verifier_prompt`           | `string`  | None     | Optional extra instructions appended to the built-in goal verifier prompt              |
| `verifier_system`           | `string`  | Built-in | Optional custom system prompt for the goal verifier                                    |
| `cooldown_secs`             | `integer` | `5`      | Base cooldown delay in seconds before invoking the verifier on `Stop`                  |
| `max_backoff_secs`          | `integer` | `300`    | Upper bound in seconds for exponential backoff after consecutive errors (`0` disables) |
| `state_dir`                 | `string`  | XDG      | Optional state directory override (`$XDG_STATE_HOME/ox/goals`, ignored in `--overlay`) |

### Completeness Gate (`[completeness_gate]`)

When no active goal is set for the current session and `[completeness_gate]` is enabled, `ox-plugin-goal` evaluates `prompt`, `recent_messages`, and `last_assistant_message` from the `Stop` hook payload to verify that the assistant fulfilled the user's latest request.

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

## CLI Flags

| Flag              | Value  | Description                                                               |
| ----------------- | ------ | ------------------------------------------------------------------------- |
| `-c`, `--config`  | `PATH` | Load global (Layer 1) TOML goal configuration files in order (repeatable) |
| `-o`, `--overlay` | `PATH` | Load project (Layer 2) non-weakening TOML goal overlay files (repeatable) |
| `-V`, `--version` | None   | Print the plugin name and version, then exit                              |

## Commands and Tools

### `/goal` Subcommands

| Command                                                               | Description                                                                   |
| --------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| `/goal` or `/goal status`                                             | Show the active session goal, progress, round count, elapsed time, and spend  |
| `/goal <objective> [--max-rounds N] [--max-hours H] [--max-cost USD]` | Start or replace the session goal with optional round, duration, and USD caps |
| `/goal pause`                                                         | Pause automatic `Stop` hook verification while keeping the goal saved         |
| `/goal resume`                                                        | Resume a paused session goal                                                  |
| `/goal clear`                                                         | Clear the session goal and its standing notice                                |

### Deferred Model Tools

| Tool          | `read_only` | `parallel_safe` | Description                            |
| ------------- | ----------- | --------------- | -------------------------------------- |
| `goal_status` | `true`      | `true`          | Inspect the current session goal state |
| `goal_update` | `true`      | `false`         | Record progress milestones on the goal |
| `goal_report` | `true`      | `false`         | Mark a terminal outcome for the goal   |

## State and Protocol Behavior

- **State persistence**: Stores per-session JSON atomically with `0600` permissions at `$XDG_STATE_HOME/ox/goals/<session_id>.json` after validating `session_id` against path traversal and rejecting symlinks.
- **4-state verdicts**: Parses `completed`, `continue`, `blocked`, and `impossible` JSON verdicts from `host/complete`. Terminates immediately on `completed`, `blocked`, or `impossible`. On `continue`, enqueues `next_step` via `host/enqueue_prompt` and returns `block: false` from `Stop` so multi-round goals start fresh turns without tripping `max_stop_blocks` (deactivating the goal if enqueueing fails). Transient verifier errors retry in-place with cancellable exponential backoff before marking the goal `blocked` at the consecutive error cap.
- **Standing state and notices**: Advertises `capabilities.standing_hooks = true` and `capabilities.cancellation = true`, emitting per-session `host/notice` updates under `goal:<session_id>` and `host/standing_state` counts while goals are active, and clearing both when a goal is paused, cleared, or reaches a terminal verdict.
- **Session and restart lifecycle**: Detaching a client with `/detach` leaves the session live in the [Daemon] so the goal loop continues autonomously until completion, a budget cap, or pause. Closing a session via `session/close` or last-client daemon `/quit` fires `SessionEnd` with `reason: "close"`, which pauses any active goal on disk, clears its notice, and drops `host/standing_state` (normal run-end and subagent `SessionEnd` hooks leave active goals untouched). On `initialize`, active standing state starts at zero without scanning persisted goal files so stale goals never auto-resume across daemon restarts or block idle shutdown, while a live session whose plugin restarts resumes tracking on its next `Stop` hook.
- **Cancellation**: Honors `$/cancelRequest` during cooldown backoff sleeps and in-flight `host/complete` and `host/enqueue_prompt` calls, replying with JSON-RPC error `-32800`.

See [Official Plugins] for auto-enablement and override configuration.

[Daemon]: ../../docs/reference/core/daemon.md
[Official Plugins]: ../../docs/reference/plugins/index.md
