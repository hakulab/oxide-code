---
title: CLI
description: Shipped ox subcommands, shared flags, and session storage paths.
sidebar:
  order: 2
---

This page documents the shipped `ox` subcommands, flags, and session storage.

## Shared Flags

### Provider Flags

Model-backed commands (`acp`, `chat`, `complete`, and `run`) accept these flags:

| Flag                       | Description                                                                          |
| -------------------------- | ------------------------------------------------------------------------------------ |
| `--api-key <key>`          | Override the API key when no credential is set in config                             |
| `--base-url <url>`         | Override the provider base URL                                                       |
| `--config <path>`          | Path to a [TOML configuration][Configuration] file (also read from `OX_CONFIG`)      |
| `-m`, `--model <name>`     | Model key in `[models]`, or a wire model ID without configuration                    |
| `--profile <name>`         | Named [agent profile][Profiles] from config or `profiles/` (fails fast when missing) |
| `--reasoning-effort <lvl>` | Requested [reasoning effort]                                                         |
| `-s`, `--system <text>`    | Optional system instruction                                                          |

When `--config` and `OX_CONFIG` are unset, `ox` looks for `$XDG_CONFIG_HOME/ox/config.toml`. An explicit `--config` or `OX_CONFIG` path that does not exist returns an error.

With configuration loaded, `ox` looks up a `[models]` key from `--model`, the selected profile, or `default_model`, in that order. Without configuration, `ox` uses the `google` wire and requires a model ID from `--model` or the selected profile.

### Workspace Flags

Agent-loop commands (`acp`, `chat`, and `run`) accept these flags:

| Flag                  | Description                                                                                           |
| --------------------- | ----------------------------------------------------------------------------------------------------- |
| `-C`, `--cwd <path>`  | Working directory for tools and workspace resources (defaults to current)                             |
| `--max-turns <count>` | Maximum number of model turns per prompt (`≥ 1`, defaults to profile `max_turns` or unlimited)        |
| `--mode <mode>`       | Initial [session mode][Permissions], overriding `session_mode`                                        |
| `--trust`             | Trust the working directory for this invocation to load project-local resources (see [Project Trust]) |

### Session Flags

Session-backed commands (`chat` and `run`) accept these flags:

| Flag                  | Description                                                                                                   |
| --------------------- | ------------------------------------------------------------------------------------------------------------- |
| `-c`, `--continue`    | Resume the most recently updated session                                                                      |
| `--fork`              | Fork the resumed or most recent session into a new session                                                    |
| `--no-session`        | Run without reading or persisting session state                                                               |
| `-r`, `--resume [id]` | Resume an existing session by identifier, or open the interactive session picker when omitted (`ox` / `chat`) |
| `--session <id>`      | Resume an existing session by identifier                                                                      |
| `--session-db <path>` | Override the SQLite session database path                                                                     |

On `ox run`, `-r` / `--resume <id>` requires a session identifier. Passing `--fork` with `-r` / `--resume` also requires a session identifier (use `--fork` alone to fork the latest session, or press `Ctrl+F` inside the interactive picker).

## Subcommands

### `ox` / `ox chat`

Launches the interactive terminal UI. Running `ox` with no subcommand is equivalent to `ox chat`. Accepts [Provider][provider-flags], [Workspace][workspace-flags], and [Session][session-flags] flags. See [Commands] and [Keybindings] for interactive slash commands and keyboard shortcuts.

| Flag              | Description                                                                           |
| ----------------- | ------------------------------------------------------------------------------------- |
| `--daemon`        | Host the session in the local `ox daemon` (auto-starting if needed)                   |
| `--no-daemon`     | Run standalone without connecting to `ox daemon` (also settable via `OX_NO_DAEMON=1`) |
| `--socket <path>` | Override the `ox daemon` Unix domain socket path (also read from `OX_DAEMON_SOCKET`)  |

By default (`[daemon].enabled = "auto"`), `ox chat` auto-starts and connects to `ox daemon` in normal local environments, and falls back to standalone in CI or when standalone-only per-invocation flags are passed (see [`[daemon]`][configuration-daemon]). When daemon mode is forced (`--daemon` or `[daemon].enabled = true` without `--no-daemon`), those flags are rejected. Configure daemon-wide defaults on `ox daemon start` / `ox daemon restart`, or pass `--no-daemon` (or `OX_NO_DAEMON=1`) to run standalone. `OX_CONFIG` loads `[daemon]` and TUI settings and is inherited when auto-starting the daemon.

### `ox acp`

Serves Agent Client Protocol (ACP) clients over newline-delimited JSON-RPC 2.0 on stdin and stdout. Accepts [Provider][provider-flags] and [Workspace][workspace-flags] flags, plus `--no-session` and `--session-db <path>` from [Session][session-flags] flags. See the [ACP] reference for supported methods and streaming notifications.

| Flag              | Description                                                                          |
| ----------------- | ------------------------------------------------------------------------------------ |
| `--daemon`        | Bridge stdio to the local `ox daemon` Unix socket (auto-starting if needed)          |
| `--no-daemon`     | Run a standalone in-process ACP server (also settable via `OX_NO_DAEMON=1`)          |
| `--socket <path>` | Override the `ox daemon` Unix domain socket path (also read from `OX_DAEMON_SOCKET`) |

Under `[daemon].enabled = "auto"`, `ox acp` runs standalone by default to match a 1:1 editor stdio lifecycle. Pass `--daemon` (or set `[daemon].enabled = true`) to bridge stdio to the shared daemon socket. In daemon bridge mode, `ox acp` forwards ACP requests unchanged and rejects all standalone [Provider][provider-flags], [Workspace][workspace-flags], and [Session][session-flags] CLI flags. `OX_CONFIG` loads `[daemon]` settings and is inherited when auto-starting the daemon. To set an initial mode, use `ox acp --no-daemon --mode <mode>` or let the ACP client send `session/set_mode` after it opens a daemon session.

### `ox attach`

Attaches to a live session hosted by `ox daemon`. When stdin and stdout are TTYs (unless `--raw` is passed), it launches the interactive TUI attached to the session. Otherwise it streams text updates to stdout until interrupted (`Ctrl+C`) or the session closes, detaching cleanly without terminating the session.

| Flag              | Description                                                                          |
| ----------------- | ------------------------------------------------------------------------------------ |
| `<session-id>`    | Identifier of the live daemon session to attach to (required)                        |
| `--observer`      | Attach as a read-only observer without receiving permission or elicitation prompts   |
| `--raw`           | Stream raw text output to stdout instead of launching the interactive TUI            |
| `--socket <path>` | Override the `ox daemon` Unix domain socket path (also read from `OX_DAEMON_SOCKET`) |
| `--config <path>` | Path to a TOML configuration file (also read from `OX_CONFIG`)                       |

### `ox auth`

Manages interactive authentication for providers configured with [`auth_plugin`][Configuration]. Accepts `--config <path>` (also read from `OX_CONFIG`) and `-C` / `--cwd <path>` globally. When `[provider]` is omitted, `ox auth` selects the default model's provider if it configures `auth_plugin`, or the sole provider with `auth_plugin` configured.

- `ox auth login [provider] [--device] [--no-browser]`: Run interactive authentication via the provider's auth plugin (`--device` requests the headless device-code flow, `--no-browser` skips opening a browser automatically).
- `ox auth status [provider]`: Print authentication state, account metadata, and expiry without printing tokens or secrets.
- `ox auth logout [provider]`: Clear stored credentials for the resolved provider.

### `ox daemon`

Manages the local Unix-socket session host daemon. Accepts `--socket <path>` (also read from `OX_DAEMON_SOCKET`) and `--config <path>` (also read from `OX_CONFIG`) globally.

- `ox daemon start [--foreground] [--session-db <path>] [--no-session] [--trust]`: Start the local daemon in the background (or in the foreground with `--foreground` for `systemd` / `launchd`).
- `ox daemon stop [--force]`: Stop a running local daemon (`--force` aborts active turns immediately).
- `ox daemon status [--json]`: Show daemon liveness, PID, socket path, uptime, attached client count, and live sessions (or pretty-printed JSON with `--json`).
- `ox daemon restart [--session-db <path>] [--no-session] [--trust]`: Stop any running daemon and start a fresh background instance.

For persistent user service supervision, example templates are provided for [systemd][daemon-systemd] and [launchd][daemon-launchd].

### `ox run`

Runs the multi-turn agent loop non-interactively and streams output to stdout. Accepts [Provider][provider-flags], [Workspace][workspace-flags], and [Session][session-flags] flags.

| Flag                    | Description                                                                            |
| ----------------------- | -------------------------------------------------------------------------------------- |
| `-p`, `--prompt <text>` | Prompt text to send to the model (required)                                            |
| `-a`, `--attach <path>` | File path to attach to the user prompt (repeatable)                                    |
| `--daemon`              | Host the session in the local `ox daemon` (auto-starting if needed)                    |
| `--no-daemon`           | Run standalone without connecting to `ox daemon` (also settable via `OX_NO_DAEMON=1`)  |
| `--detach`              | Submit the prompt to the daemon and exit immediately while the turn runs in background |
| `--socket <path>`       | Override the `ox daemon` Unix domain socket path (also read from `OX_DAEMON_SOCKET`)   |

By default (`[daemon].enabled = "auto"`), `ox run` auto-starts and connects to `ox daemon` in normal local environments, and falls back to standalone in CI or when standalone-only per-invocation flags are passed (see [`[daemon]`][configuration-daemon]). When daemon mode is forced (`--daemon`, `--detach`, or `[daemon].enabled = true` without `--no-daemon`), those flags are rejected. Configure daemon-wide defaults on `ox daemon start` / `ox daemon restart`, or pass `--no-daemon` (or `OX_NO_DAEMON=1`) to run standalone. `OX_CONFIG` loads `[daemon]` and `[attachments]` settings and is inherited when auto-starting the daemon.

### `ox complete`

Sends a single prompt directly to the configured provider without tools and streams the response. Accepts [Provider][provider-flags] flags.

| Flag                    | Description                                 |
| ----------------------- | ------------------------------------------- |
| `-p`, `--prompt <text>` | Prompt text to send to the model (required) |

### `ox doctor`

Runs offline, read-only diagnostics across [configuration][Configuration], [model catalogs][Models], [instruction files][System Prompt], [skills][Skills], prompt overrides, [plugins][Official Plugins], [hooks][Hooks], [guard rules][Guard Plugin], [OS sandbox][configuration-sandbox] backend and policy, `[daemon]` settings and socket status, SQLite databases (`sessions.db` and `stats.db`), and TLS / proxy settings. Exits with a non-zero status when any check fails.

| Flag                  | Description                                                         |
| --------------------- | ------------------------------------------------------------------- |
| `--config <path>`     | Path to a TOML configuration file (also read from `OX_CONFIG`)      |
| `-C`, `--cwd <path>`  | Working directory to inspect (defaults to current)                  |
| `--trust`             | Trust the working directory when inspecting project-local resources |
| `--session-db <path>` | Override the SQLite session database path                           |
| `--stats-db <path>`   | Override the SQLite stats database path                             |
| `--json`              | Emit the diagnostic report as pretty-printed JSON                   |

### `ox sessions`

Manages persisted SQLite conversation sessions (see [Sessions] for schema, [compaction][Compaction] epochs, and pruning semantics). Accepts `--session-db <path>` globally.

- `ox sessions list [--archived | --all]`: List persisted sessions as a parent-child tree ordered by subtree recency, indenting child sessions with tree connectors and annotating compacted sessions with `[N compacted]` and archived sessions with `[archived]`. Shows active sessions by default, or pass `--archived` for archived-only or `--all` for both.

- `ox sessions live [--json]`: List currently running `ox` sessions registered for cross-process peer messaging (pruning stale entries), or emit raw JSON with `--json`.

- `ox sessions show <id>`: Print messages for a persisted session (displays the active post-compaction history by default):

  - `--full`: Print all raw messages across every compaction epoch.
  - `--epoch <n>`: Print raw messages for a 1-based compaction epoch.
  - `--grep <pattern>`: Filter displayed messages with a case-insensitive substring match.

- `ox sessions archive <id>`: Archive a persisted session to hide it and its descendants from default listings without deleting history.

- `ox sessions unarchive <id>`: Restore a previously archived session to active listings (fails while an ancestor session remains archived).

- `ox sessions delete <id>`: Delete a persisted session and its messages.

- `ox sessions prune`: Transactionally prune persisted sessions and unreferenced attachment blobs while excluding live sessions across CLI, TUI, and ACP via advisory leases beside `sessions.db` (aborting if liveness cannot be verified). Requires at least one selection filter:

  - `--older-than <duration>`: Prune sessions not updated within `<duration>` (units: `s`, `m`, `h`, `d`, `w`, for example `30d` or `12h`).
  - `--keep-latest <n>`: Retain at least the `N` most recently updated sessions within the candidate scope.
  - `--archived-only`: Restrict pruning to effectively archived sessions (directly archived or descended from an archived ancestor).
  - `--dry-run`: Print matching sessions and orphaned blobs read-only without creating a missing database or modifying session data.

- `ox sessions vacuum`: Compact `sessions.db`, truncate its `-wal` sidecar, and print before / after sizes and reclaimed bytes.

### `ox mcp`

Calls, authenticates, and inspects MCP servers via [`ox-plugin-mcp`][MCP Plugin]. Accepts `--socket <path>` (also read from `OX_MCP_SOCK`) globally.

- `ox mcp auth <server> [-C <path>] [--config <path>]`: Run interactive OAuth 2.1 + PKCE authentication for `<server>`. When `--socket` or `OX_MCP_SOCK` is set, dispatches `/mcp auth <server>` over the running `ox-plugin-mcp` socket. Otherwise, resolves user configuration and (only when the workspace is trusted under [Project Trust]) project-local `.ox/mcp.{toml,json}`, then runs `ox-plugin-mcp auth <server>` without passing secrets in command-line arguments.
- `ox mcp list [--json]`: List available MCP tools over the local Unix socket as tab-separated `<name>\t<description>` lines, or as formatted JSON with `--json`.
- `ox mcp call <tool> [json]`: Call `<server>__<tool>` over the local Unix socket with a JSON object of arguments. When `[json]` is omitted or `-`, `ox` reads the JSON arguments from stdin (defaulting to `{}` when stdin is empty). Writes tool output to stdout and exits with a non-zero status on RPC or tool errors.

### `ox plugin`

Inspects and validates out-of-process stdio JSON-RPC plugins. `ox plugin test` runs offline protocol conformance checks against a plugin executable, configured `[[plugins]]` name, or official plugin name (see [Plugin Protocol conformance harness]):

```bash
ox plugin test <target> [--config <path>] [--timeout-ms <ms>] \
  [--plugin-config <json>] [--json] [-- <args>...]
```

## Session Database Path

By default, `ox acp`, `ox chat`, `ox daemon`, `ox doctor`, `ox run`, and `ox sessions` resolve the SQLite database path in this order:

1. `--session-db <path>`
2. `$XDG_DATA_HOME/ox/sessions.db`

## Logging

`ox` writes structured diagnostic logs to `$XDG_STATE_HOME/ox/logs/ox.log`, rotating at 5 MiB and retaining 3 backups (`ox.log.1`..`ox.log.3`). Common credential patterns (`sk-...`, `AIza...`, `Bearer ...`, `Authorization`, `x-api-key`, `x-goog-api-key`) are redacted before log lines are written.

| Variable        | Description                                                                                          |
| --------------- | ---------------------------------------------------------------------------------------------------- |
| `OX_LOG`        | Log filter directive (overrides `RUST_LOG`, defaults to `info` for `ox` crates and `warn` elsewhere) |
| `OX_LOG_STDERR` | Set to `1` to mirror scrubbed logs to stderr in non-TUI modes (ignored in TUI mode)                  |

When `OX_LOG` and `RUST_LOG` are unset, the default filter directive is:

```text
warn,ox=info,ox_core=info,ox_tui=info,ox_acp=info,ox_daemon=info
```

[ACP]: ../extensions/acp.md
[Commands]: ../tui/commands.md
[Compaction]: compaction.md
[Configuration]: configuration.md
[configuration-daemon]: configuration.md#daemon
[configuration-sandbox]: configuration.md#sandbox
[daemon-launchd]: ../../../contrib/daemon/com.oxide-code.ox-daemon.plist
[daemon-systemd]: ../../../contrib/daemon/ox-daemon.service
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[Hooks]: ../extensions/hooks.md
[Keybindings]: ../tui/keybindings.md
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: models.md
[Official Plugins]: ../plugins/index.md
[Permissions]: permissions.md
[Plugin Protocol conformance harness]: ../plugins/protocol.md#conformance-test-harness-ox-plugin-test
[Profiles]: configuration.md#profiles
[Project Trust]: trust.md
[provider-flags]: #provider-flags
[reasoning effort]: models.md#reasoning-effort-clamping
[session-flags]: #session-flags
[Sessions]: sessions.md
[Skills]: ../extensions/skills.md
[System Prompt]: system-prompt.md
[workspace-flags]: #workspace-flags
