---
title: CLI
description: Shipped ox subcommands, shared flags, and session storage paths.
sidebar:
  order: 2
---

This page documents the shipped `ox` subcommands, flags, and session storage.

## Subcommands at a Glance

| Subcommand                    | Purpose                                                                  |
| ----------------------------- | ------------------------------------------------------------------------ |
| [`ox` / `ox chat`][cmd-chat]  | Launch the interactive terminal UI (default when no subcommand is given) |
| [`ox run`][cmd-run]           | Run the multi-turn agent loop non-interactively and stream output        |
| [`ox complete`][cmd-complete] | Send a single prompt directly to the provider without tools              |
| [`ox acp`][cmd-acp]           | Serve Agent Client Protocol clients over stdio JSON-RPC                  |
| [`ox attach`][cmd-attach]     | Attach to a live session hosted by `ox daemon`                           |
| [`ox daemon`][cmd-daemon]     | Start, stop, inspect, or restart the local session host daemon           |
| [`ox sessions`][cmd-sessions] | List, inspect, archive, delete, prune, or vacuum persisted sessions      |
| [`ox auth`][cmd-auth]         | Log in, check status, or log out for `auth_plugin` providers             |
| [`ox models`][cmd-models]     | Sync, list, and inspect the layered model catalog                        |
| [`ox mcp`][cmd-mcp]           | Authenticate, list, and call tools on configured MCP servers             |
| [`ox doctor`][cmd-doctor]     | Run offline diagnostics across config, extensions, sandbox, and storage  |
| [`ox plugin`][cmd-plugin]     | Run offline protocol conformance checks against plugins                  |

## Shared Flags

### Provider Flags

Model-backed commands (`acp`, `chat`, `complete`, and `run`) accept these flags:

| Flag                       | Description                                                                                               |
| -------------------------- | --------------------------------------------------------------------------------------------------------- |
| `--api-key <key>`          | Override the API key when no credential is set in config                                                  |
| `--base-url <url>`         | Override the provider base URL                                                                            |
| `--config <path>`          | Top-level global flag specifying a [TOML configuration][Configuration] file (also read from `OX_CONFIG`)  |
| `-m`, `--model <name>`     | Model key in `[models]`, `@<role>` alias in `[model_roles]`, or a wire model ID without configuration     |
| `--no-profile`             | Disable any configured `default_profile` for this run (conflicts with `--profile`)                        |
| `--profile <name>`         | Named [agent profile][Profiles] from config or `profiles/` (overrides `default_profile`, fails if absent) |
| `--reasoning-effort <lvl>` | Requested [reasoning effort]                                                                              |
| `-s`, `--system <text>`    | Optional system instruction                                                                               |

`--config <path>` is accepted globally before or after any subcommand. When `--config` and `OX_CONFIG` are unset, `ox` looks for `$XDG_CONFIG_HOME/ox/config.toml`. An explicit `--config` or `OX_CONFIG` path that does not exist returns an error.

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

On `ox run`, `-r` / `--resume <id>` requires a session identifier. Passing `--fork` with `-r` / `--resume` also requires a session identifier (use `--fork` alone to fork the latest session, or press <kbd>Ctrl+F</kbd> inside the interactive picker).

## Subcommands

### `ox` / `ox chat`

Launches the interactive terminal UI. Running `ox` with no subcommand is equivalent to `ox chat`. Accepts [Provider][provider-flags], [Workspace][workspace-flags], and [Session][session-flags] flags. See [Commands] and [Keybindings] for interactive slash commands and keyboard shortcuts.

| Flag              | Description                                                                           |
| ----------------- | ------------------------------------------------------------------------------------- |
| `--daemon`        | Host the session in the local `ox daemon` (auto-starting if needed)                   |
| `--no-daemon`     | Run standalone without connecting to `ox daemon` (also settable via `OX_NO_DAEMON=1`) |
| `--socket <path>` | Override the `ox daemon` Unix domain socket path (also read from `OX_DAEMON_SOCKET`)  |

By default (`[daemon].enabled = "auto"`), `ox chat` connects to an on-demand local `ox daemon` and falls back to standalone in CI or when incompatible per-invocation flags are passed. See [Daemon] for routing rules, standalone-only flags, and `OX_CONFIG` inheritance.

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

By default (`[daemon].enabled = "auto"`), `ox run` connects to an on-demand local `ox daemon` and falls back to standalone in CI or when incompatible per-invocation flags are passed. See [Daemon] for routing rules, `--detach` precedence, and standalone-only flags.

### `ox complete`

Sends a single prompt directly to the configured provider without tools and streams the response. Accepts [Provider][provider-flags] flags.

| Flag                    | Description                                 |
| ----------------------- | ------------------------------------------- |
| `-p`, `--prompt <text>` | Prompt text to send to the model (required) |

### `ox acp`

Serves Agent Client Protocol (ACP) clients over newline-delimited JSON-RPC 2.0 on stdin and stdout. Accepts [Provider][provider-flags] and [Workspace][workspace-flags] flags, plus `--no-session` and `--session-db <path>` from [Session][session-flags] flags. See the [ACP] reference for supported methods and streaming notifications.

| Flag              | Description                                                                          |
| ----------------- | ------------------------------------------------------------------------------------ |
| `--daemon`        | Bridge stdio to the local `ox daemon` Unix socket (auto-starting if needed)          |
| `--no-daemon`     | Run a standalone in-process ACP server (also settable via `OX_NO_DAEMON=1`)          |
| `--socket <path>` | Override the `ox daemon` Unix domain socket path (also read from `OX_DAEMON_SOCKET`) |

Under `[daemon].enabled = "auto"`, `ox acp` runs standalone by default to match a 1:1 editor stdio lifecycle, while `--daemon` (or `[daemon].enabled = true`) bridges stdio to the shared daemon socket. In daemon bridge mode, standalone provider, workspace, and session CLI flags are rejected (see [Daemon]).

### `ox attach`

Attaches to a live session hosted by `ox daemon`. When stdin and stdout are TTYs (unless `--raw` is passed), it launches the interactive TUI attached to the session. Otherwise it streams text updates to stdout until interrupted (<kbd>Ctrl+C</kbd>) or the session closes, detaching cleanly without terminating the session.

| Flag              | Description                                                                                            |
| ----------------- | ------------------------------------------------------------------------------------------------------ |
| `[session-id]`    | Identifier of the live daemon session to attach to (auto-selects when exactly one live session exists) |
| `--observer`      | Attach as a read-only observer without receiving permission or elicitation prompts                     |
| `--raw`           | Stream raw text output to stdout instead of launching the interactive TUI                              |
| `--socket <path>` | Override the `ox daemon` Unix domain socket path (also read from `OX_DAEMON_SOCKET`)                   |
| `--config <path>` | Top-level global flag specifying a TOML configuration file (also read from `OX_CONFIG`)                |

### `ox daemon`

Manages the local Unix-socket session host [daemon][Daemon]. Accepts `--socket <path>` (`OX_DAEMON_SOCKET`) and `--config <path>` (`OX_CONFIG`) globally.

| Subcommand          | Description                                                                                                                                       |
| ------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ox daemon start`   | Start the local daemon in the background (accepts `--foreground` for `systemd` / `launchd`, `--session-db <path>`, `--no-session`, and `--trust`) |
| `ox daemon stop`    | Stop a running local daemon (pass `--force` to abort active turns immediately)                                                                    |
| `ox daemon status`  | Show daemon liveness, PID, socket path, uptime, attached client count, and live sessions (pass `--json` for pretty-printed JSON)                  |
| `ox daemon restart` | Stop any running daemon and start a fresh background instance (accepts `--session-db <path>`, `--no-session`, and `--trust`)                      |

For persistent user service supervision, example templates are provided for [systemd][daemon-systemd] and [launchd][daemon-launchd].

### `ox sessions`

Manages persisted SQLite conversation sessions (see [Sessions] for storage, [compaction][Compaction] epochs, and pruning semantics). Accepts `--session-db <path>` globally.

| Subcommand                   | Description                                                                                                                                                                                                              |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `ox sessions list`           | List persisted sessions as a parent-child tree ordered by subtree recency, indenting children and annotating `[N compacted]` and `[archived]` (active only by default, `--archived` for archived-only, `--all` for both) |
| `ox sessions live`           | List currently running `ox` sessions registered for cross-process peer messaging (pruning stale entries), or emit raw JSON with `--json`                                                                                 |
| `ox sessions show <id>`      | Print messages for a persisted session (displays active post-compaction history by default, see flags below)                                                                                                             |
| `ox sessions archive <id>`   | Archive a persisted session to hide it and its descendants from default listings without deleting history                                                                                                                |
| `ox sessions unarchive <id>` | Restore a previously archived session to active listings (fails while an ancestor session remains archived)                                                                                                              |
| `ox sessions delete <id>`    | Delete a persisted session and its messages                                                                                                                                                                              |
| `ox sessions prune`          | Transactionally prune persisted sessions and unreferenced attachment blobs while excluding live sessions across CLI, TUI, and ACP via advisory leases beside `sessions.db` (see flags below)                             |
| `ox sessions vacuum`         | Compact `sessions.db`, truncate its `-wal` sidecar, and print before / after sizes and reclaimed bytes                                                                                                                   |

#### `ox sessions show <id>` Flags

| Flag               | Description                                                       |
| ------------------ | ----------------------------------------------------------------- |
| `--full`           | Print all raw messages across every compaction epoch              |
| `--epoch <n>`      | Print raw messages for a 1-based compaction epoch                 |
| `--grep <pattern>` | Filter displayed messages with a case-insensitive substring match |

#### `ox sessions prune` Flags

Aborts if liveness cannot be verified, and requires at least one selection filter:

| Flag                      | Description                                                                                                        |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `--older-than <duration>` | Prune sessions not updated within `<duration>` (units: `s`, `m`, `h`, `d`, `w`, for example `30d` or `12h`)        |
| `--keep-latest <n>`       | Retain at least the `N` most recently updated sessions within the candidate scope                                  |
| `--archived-only`         | Restrict pruning to effectively archived sessions (directly archived or descended from an archived ancestor)       |
| `--dry-run`               | Print matching sessions and orphaned blobs read-only without creating a missing database or modifying session data |

### `ox auth`

Manages interactive authentication for providers configured with [`auth_plugin`][configuration-credentials]. Accepts `--config <path>` (also read from `OX_CONFIG`) and `-C` / `--cwd <path>` globally. When `[provider]` is omitted, `ox auth` selects the default model's provider if it configures `auth_plugin`, or the sole provider with `auth_plugin` configured.

| Subcommand                  | Description                                                                                                                                                                     |
| --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ox auth login [provider]`  | Run interactive authentication via the provider's auth plugin (accepts `--device` for the headless device-code flow and `--no-browser` to skip opening a browser automatically) |
| `ox auth status [provider]` | Print authentication state, account metadata, and expiry without printing tokens or secrets                                                                                     |
| `ox auth logout [provider]` | Clear stored credentials for the resolved provider                                                                                                                              |

### `ox models`

Inspects and refreshes the layered [model catalog][Models]:

| Subcommand                | Description                                                                                                    |
| ------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `ox models sync`          | Fetch `models.dev` into `$XDG_CACHE_HOME/ox/catalog/models.toml` (ETag cached, pass `--force` to bypass cache) |
| `ox models list [filter]` | List models from the merged catalog, optionally filtered by ID, display name, or wire                          |
| `ox models info <id>`     | Print resolved metadata, capabilities, reasoning efforts, and pricing for a single model                       |

### `ox mcp`

Calls, authenticates, and inspects MCP servers via [`ox-plugin-mcp`][MCP Plugin]. Accepts `--socket <path>` (also read from `OX_MCP_SOCK`) globally.

| Subcommand                  | Description                                                                                                                                                       |
| --------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ox mcp auth <server>`      | Run interactive OAuth 2.1 + PKCE authentication for `<server>` (accepts `-C <path>` and `--config <path>`)                                                        |
| `ox mcp list`               | List available MCP tools over the local Unix socket as tab-separated `<name>\t<description>` lines (pass `--json` for formatted JSON)                             |
| `ox mcp call <tool> [json]` | Call `<server>__<tool>` over the local Unix socket with a JSON object of arguments, reading stdin when `[json]` is omitted or `-` (defaulting to `{}` when empty) |

For `ox mcp auth <server>`, when `--socket` or `OX_MCP_SOCK` is set, `ox` dispatches `/mcp auth <server>` over the running `ox-plugin-mcp` socket. Otherwise it resolves user configuration and (when the workspace is trusted under [Project Trust]) project-local `.ox/mcp.{toml,json}`, then runs `ox-plugin-mcp auth <server>` without passing secrets in command-line arguments. `ox mcp call` writes tool output to stdout and exits with a non-zero status on RPC or tool errors.

### `ox doctor`

Runs offline, read-only diagnostics and exits with a non-zero status when any check fails:

- **Configuration and models**: [Configuration], [model catalogs][Models], and TLS / proxy settings.
- **Workspace resources**: [Instruction files][System Prompt], [packages][Packages], [skills][Skills], and prompt overrides.
- **Extensions and policy**: [Plugins][Official Plugins], [hooks][Hooks], [guard rules][Guard Plugin], and [OS sandbox][configuration-sandbox] backend and policy.
- **Runtime and storage**: `[daemon]` settings and socket status, plus SQLite databases (`sessions.db` and `stats.db`).

| Flag                  | Description                                                         |
| --------------------- | ------------------------------------------------------------------- |
| `--config <path>`     | Path to a TOML configuration file (also read from `OX_CONFIG`)      |
| `-C`, `--cwd <path>`  | Working directory to inspect (defaults to current)                  |
| `--trust`             | Trust the working directory when inspecting project-local resources |
| `--session-db <path>` | Override the SQLite session database path                           |
| `--stats-db <path>`   | Override the SQLite stats database path                             |
| `--json`              | Emit the diagnostic report as pretty-printed JSON                   |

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

`ox` writes structured diagnostic logs to `$XDG_STATE_HOME/ox/logs/ox.log`, rotating at 5 MiB and retaining 3 backups (`ox.log.1`..`ox.log.3`). Common API keys, bearer tokens, and auth headers are redacted before log lines are written.

| Variable        | Description                                                                                              |
| --------------- | -------------------------------------------------------------------------------------------------------- |
| `OX_LOG`        | Log filter directive (overrides `RUST_LOG`, defaults to `info` for `ox` components and `warn` elsewhere) |
| `OX_LOG_STDERR` | Set to `1` to mirror scrubbed logs to stderr in non-TUI modes (ignored in TUI mode)                      |

Set `OX_LOG=debug` for verbose diagnostics across all components, or `OX_LOG=warn` to reduce log volume.

[ACP]: ../extensions/acp.md
[cmd-acp]: #ox-acp
[cmd-attach]: #ox-attach
[cmd-auth]: #ox-auth
[cmd-chat]: #ox--ox-chat
[cmd-complete]: #ox-complete
[cmd-daemon]: #ox-daemon
[cmd-doctor]: #ox-doctor
[cmd-mcp]: #ox-mcp
[cmd-models]: #ox-models
[cmd-plugin]: #ox-plugin
[cmd-run]: #ox-run
[cmd-sessions]: #ox-sessions
[Commands]: ../tui/commands.md
[Compaction]: compaction.md
[Configuration]: configuration.md
[configuration-credentials]: configuration.md#credential-resolution-precedence
[configuration-sandbox]: configuration.md#sandbox
[Daemon]: daemon.md
[daemon-launchd]: ../../../contrib/daemon/com.oxide-code.ox-daemon.plist
[daemon-systemd]: ../../../contrib/daemon/ox-daemon.service
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[Hooks]: ../extensions/hooks.md
[Keybindings]: ../tui/keybindings.md
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: models.md
[Official Plugins]: ../plugins/index.md
[Packages]: ../extensions/packages.md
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
