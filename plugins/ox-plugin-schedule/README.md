# ox-plugin-schedule

`ox-plugin-schedule` is the official timer, cron, and model self-scheduling plugin for `oxide-code`. It persists one-shot timers, fixed-interval schedules, and timezone-aware 5-field cron jobs in `$XDG_STATE_HOME/ox/schedules.json` by default, and delivers due prompts to live sessions over `host/enqueue_prompt`.

## Building

```bash
cargo build --release -p ox-plugin-schedule
nix build '.#ox-plugin-schedule'
```

## Usage

Run `/schedule` interactively to inspect and manage scheduled prompts:

- `/schedule` or `/schedule list`: Displays active and paused schedules in a Markdown table.
- `/schedule add in <duration> <prompt>`: Schedules a one-shot wake-up after a relative duration (`30s`, `10m`, `2h`, `1d`, or compound `1h30m`).
- `/schedule add every <duration> <prompt>`: Schedules a recurring fixed-interval wake-up.
- `/schedule add cron "<5-field>" [tz <iana>] <prompt>`: Schedules a recurring 5-field cron job (`minute hour dom month dow`) in the specified IANA timezone or the local system timezone.
- `/schedule add <iso-timestamp> <prompt>`: Schedules a one-shot wake-up at an ISO-8601 / RFC 3339 timestamp (`at <iso-timestamp> <prompt>` is also accepted).
- `/schedule pause <id>` / `/schedule resume <id>` / `/schedule cancel <id>`: Pauses, resumes, or removes a schedule by ID.

## Deferred Model Tools

`ox-plugin-schedule` exposes deferred tools (`deferred: true`) so the model can schedule and manage wake-ups on demand without adding schema overhead to ordinary turns. All model tool calls require a non-empty `session_id` and scope listing and cancellation strictly to that session:

- `schedule_create`: Creates a one-shot (`in_secs` or `fire_at`), interval (`every_secs`), or 5-field `cron` (with optional `tz`) schedule bound to the active session.
- `schedule_list`: Returns persisted schedules as JSON, optionally filtering out paused or completed entries via `include_disabled: false`.
- `schedule_cancel`: Cancels and removes a schedule by ID.

## Scheduling and Misfire Semantics

- **Single timer loop**: One background task sleeps until the earliest due schedule and wakes immediately on store mutations or shutdown.
- **Misfire policy**: Recurring interval and cron schedules skip missed occurrences after host sleep and advance `next_fire_at_ms` strictly past the current wall clock to avoid catch-up storms. One-shot timers fire once if within the 5-minute grace window and auto-disable immediately afterward.
- **Standing state**: Emits `host/standing_state` whenever the count of enabled schedules changes (and on startup when non-zero) so hosts keep the daemon alive while schedules are armed.
- **Daemon singleton**: Registered as a daemon-global official plugin so a single scheduler instance serves all workspaces without duplicate cron firing.

## Store Resolution

`ox-plugin-schedule` writes its schema-v1 JSON store atomically with `0o600` file permissions and a `0o700` parent directory. It resolves the store path in precedence order (highest to lowest):

1. `config.store_path` configured under `[[plugins]].config`
2. The `OX_SCHEDULE_STORE` environment variable
3. `$XDG_STATE_HOME/ox/schedules.json` (falling back to `$HOME/.local/state/ox/schedules.json`)

## Configuration

`ox` auto-enables `ox-plugin-schedule` under `name = "schedule"` whenever the binary is available beside `ox` or on `PATH`. Override the store path via `[[plugins]].config`:

```toml title="config.toml"
[[plugins]]
name = "schedule"
config = { store_path = "/path/to/schedules.json" }
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Protocol Behavior

- **`initialize`**: Reads optional `config.store_path`, loads the schedule store, starts the timer engine, emits `host/standing_state` if enabled schedules exist, and returns a manifest advertising `capabilities.standing_hooks`, the `/schedule` command, and the deferred scheduling tools.
- **`command/list`**: Returns `{ commands }` listing `/schedule`.
- **`command/invoke`**: Executes `/schedule` subcommands and returns Markdown output.
- **`tool/call`**: Executes `schedule_create`, `schedule_list`, and `schedule_cancel`.
- **`shutdown`**: Cancels the timer loop, replies `{}`, and exits cleanly.

[Official Plugins]: ../../docs/reference/plugins/index.md
