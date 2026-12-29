# ox-plugin-schedule

`ox-plugin-schedule` is the official timer, cron, and model self-scheduling plugin for `oxide-code`. It persists one-shot timers, fixed-interval schedules, and timezone-aware 5-field cron jobs in `$XDG_STATE_HOME/ox/schedules.json` by default, and delivers due prompts to sessions over `host/enqueue_prompt`.

## Building

```bash
cargo build --release -p ox-plugin-schedule
nix build '.#ox-plugin-schedule'
```

## Usage

Run `/schedule` interactively to inspect and manage scheduled prompts:

| Command                                               | Description                                                                                                      |
| ----------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| `/schedule` or `/schedule list`                       | Display active and paused schedules in a Markdown table                                                          |
| `/schedule add in <duration> <prompt>`                | Schedule a one-shot wake-up after a relative duration (`30s`, `10m`, `2h`, `1d`, or `1h30m`)                     |
| `/schedule add every <duration> <prompt>`             | Schedule a recurring fixed-interval wake-up                                                                      |
| `/schedule add cron "<5-field>" [tz <iana>] <prompt>` | Schedule a recurring 5-field cron job (`minute hour dom month dow`) in the given IANA timezone or local timezone |
| `/schedule add [at] <iso-timestamp> <prompt>`         | Schedule a one-shot wake-up at an ISO-8601 / RFC 3339 timestamp                                                  |
| `/schedule pause <id>`                                | Pause a schedule by ID                                                                                           |
| `/schedule resume <id>`                               | Resume a paused schedule by ID                                                                                   |
| `/schedule cancel <id>`                               | Cancel and remove a schedule by ID                                                                               |

## Deferred Model Tools

`ox-plugin-schedule` exposes deferred tools (`deferred: true`) so the model can schedule and manage wake-ups on demand without adding schema overhead to ordinary turns. All model tool calls require a non-empty `session_id` and scope listing and cancellation strictly to that session:

| Tool              | Description                                                                                                       |
| ----------------- | ----------------------------------------------------------------------------------------------------------------- |
| `schedule_create` | Create a one-shot (`in_secs` or `fire_at`), interval (`every_secs`), or 5-field `cron` (with optional `tz`) entry |
| `schedule_list`   | Return persisted schedules as JSON (pass `include_disabled: false` to omit paused or completed entries)           |
| `schedule_cancel` | Cancel and remove a schedule by ID                                                                                |

## Scheduling and Misfire Semantics

- **Single timer loop**: One background task sleeps until the earliest due schedule and wakes immediately on store mutations or shutdown.
- **Misfire policy**: Recurring interval and cron schedules fire within a 5-minute misfire grace window, then skip older missed occurrences after host sleep and advance `next_fire_at_ms` strictly past the current wall clock to avoid catch-up storms. One-shot timers fire once if within the 1-hour grace window and auto-disable immediately afterward.
- **Standing state**: Emits `host/standing_state` whenever the count of enabled schedules changes (and on startup when non-zero) so hosts keep the [daemon][Daemon] alive while schedules are armed.
- **Daemon singleton**: Registered as a daemon-global official plugin so a single scheduler instance serves all workspaces without duplicate cron firing (see [Daemon]). `ox daemon` sets `OX_SCHEDULE_SCOPE=global` by default (unless overridden in `[[plugins]].env`) so it lists, reports standing state, and fires schedules across all workspaces regardless of the daemon's startup directory, while each created schedule records the creating session's canonical working directory on disk. When a schedule fires for a stopped persisted session, the daemon hydrates it on demand and closes it again once idle and detached.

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

- **`initialize`**: Reads optional `config.store_path` and the `OX_SCHEDULE_SCOPE` environment variable captured at process startup (`global` disables workspace filtering, while any other or unset value scopes to the canonicalized working directory), loads the schedule store, starts the timer engine, emits `host/standing_state` if enabled schedules exist, and returns a manifest advertising `capabilities.standing_hooks`, the `/schedule` command, and the deferred scheduling tools.
- **`command/list`**: Returns `{ commands }` listing `/schedule`.
- **`command/invoke`**: Executes `/schedule` subcommands and returns Markdown output.
- **`tool/call`**: Executes `schedule_create`, `schedule_list`, and `schedule_cancel`.
- **`shutdown`**: Cancels the timer loop, replies `{}`, and exits cleanly.

[Daemon]: ../../docs/reference/core/daemon.md
[Official Plugins]: ../../docs/reference/plugins/index.md
