---
title: Daemon
description: Local Unix-socket session host daemon, routing rules, socket discovery, plugin pooling, and supervision.
sidebar:
  order: 11
---

`ox daemon` runs a local Unix-socket session host shared by `ox` / `ox chat`, `ox run`, `ox attach`, and `ox acp --daemon`. It keeps live sessions running across client disconnects, shares daemon-global and workspace-scoped plugins across sessions, and exposes live session listing and re-attachment.

## Routing Modes

Automatic routing is controlled by `[daemon].enabled` in [`config.toml`][configuration-daemon] and per-invocation flags:

| `[daemon].enabled` | Default routing                                                                            | Override behavior                                                                                                                                                                                       |
| ------------------ | ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `"auto"` (default) | Routes local `ox` / `ox chat` and `ox run` through `ox daemon`, auto-starting it on demand | Auto-restarts an idle mismatched daemon, and falls back to standalone in CI, for `ox acp`, on incompatible CLI flags, on `OX_CONFIG` mismatch, or on binary / version mismatch with active sessions     |
| `true`             | Routes `ox` / `ox chat`, `ox run`, and `ox acp` through `ox daemon`, including in CI       | Auto-restarts an idle mismatched daemon, and rejects incompatible CLI flags, `OX_CONFIG` mismatches, and binary / version mismatches with active sessions unless `--no-daemon` or `OX_NO_DAEMON` is set |
| `false`            | Runs standalone by default                                                                 | Routes through `ox daemon` only when `--daemon` or `ox run --detach` is passed                                                                                                                          |

Additional routing rules:

- **CI fallback**: Under `"auto"`, `ox` stays standalone whenever a standard CI environment variable (such as `CI` or `GITHUB_ACTIONS`) is enabled.
- **Opting out**: Pass `--no-daemon` or set `OX_NO_DAEMON=1` (any non-empty value except `0`, `false`, `no`, or `off`) to run standalone under `"auto"` or `true`.
- **Forcing daemon mode**: Passing `--daemon` overrides `[daemon].enabled = false` and `OX_NO_DAEMON`. Passing `ox run --detach` also forces daemon mode unless `OX_NO_DAEMON` is enabled without `--daemon`, in which case it returns an error.
- **Inherited config**: `OX_CONFIG` is allowed in daemon client mode to load `[daemon]`, `[attachments]`, and TUI settings and is inherited when auto-starting the daemon. When a daemon is already running with a different effective config path, `"auto"` mode warns on stderr and falls back to standalone, while forced daemon mode (`--daemon`, `--detach`, or `[daemon].enabled = true`) returns an error directing you to `ox daemon restart --config <path>` or `--no-daemon`.
- **Binary / version mismatch**: `daemon/status` records the running daemon's `version` and canonical `exePath`. When a client connects to a running daemon whose `version` or canonical executable path differs from the current `ox` binary (for example after a Nix or Homebrew upgrade), an idle daemon with zero live sessions is automatically stopped so the client starts a fresh daemon. When live sessions are active, `"auto"` mode warns on stderr and falls back to standalone, while forced daemon mode (`--daemon`, `--detach`, or `[daemon].enabled = true`) returns an error directing you to `ox daemon restart` or `--no-daemon`.

### Standalone-Only and Daemon-Startup-Only Flags

Under `[daemon].enabled = "auto"`, passing any flag below falls back to standalone mode. When daemon mode is forced (`--daemon`, `ox run --detach`, or `[daemon].enabled = true` without `--no-daemon`), these flags are rejected:

| Scope                               | Flags                                                                             | Where to configure for daemon sessions                                                          |
| ----------------------------------- | --------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| Daemon startup only                 | `--config`, `--session-db`, `--no-session`                                        | Pass to `ox daemon start` / `ox daemon restart`, or set `OX_CONFIG` for configuration           |
| Daemon trust boundary               | `--trust`                                                                         | Add the workspace to [`trusted.toml`][Project Trust], or run `ox daemon start --trust`          |
| Standalone only (all client modes)  | `--profile`, `--no-profile`, `--base-url`, `--api-key`, `--system`, `--max-turns` | Configure in `config.toml`, or pass `--no-daemon` for one-off standalone overrides              |
| Standalone only (`ox acp --daemon`) | `--cwd`, `--model`, `--reasoning-effort`, `--mode`                                | Send via ACP (`session/new`, `session/set_mode`, `session/set_config_option`), or `--no-daemon` |

## Socket Resolution and Logs

`ox` resolves the daemon Unix domain socket path in order:

1. `--socket <path>` CLI override
2. `OX_DAEMON_SOCKET` environment variable (ignored when empty)
3. `[daemon].socket_path` in `config.toml`
4. `$XDG_RUNTIME_DIR/ox/daemon.sock`, falling back to `$XDG_STATE_HOME/ox/daemon.sock`

If the resolved XDG path exceeds the 100-byte Unix `sun_path` limit, `ox` falls back to `/tmp/ox-<uid>-<hash>/d.sock`. The listener binds with private `0600` permissions and verifies peer credentials on every accepted connection.

Daemon lifecycle and diagnostic logs go to `$XDG_STATE_HOME/ox/logs/ox.log` (see [Logging]). Background (`ox daemon start`) and auto-started daemons capture stderr, such as panics or startup errors, in `$XDG_STATE_HOME/ox/daemon.log`, which stays empty on clean runs unless `OX_LOG_STDERR=1` is set.

## Common Workflows

```bash
# Submit a prompt in the background and print the session ID
ox run --detach -p "Run the test suite and summarize failures"

# Inspect running daemon status and live session IDs
ox daemon status

# Re-attach interactively (or pass --observer / --raw)
ox attach <session-id>
```

Inside an interactive daemon-backed TUI session, run [`/detach`][commands-detach] to leave the session running in the background and re-attach later via `ox attach <session-id>` or `/resume` (see [Sessions]).

## Lifecycle and Idle Shutdown

Manage the daemon explicitly with [`ox daemon`][cli-daemon], attach to live sessions with [`ox attach <session-id>`][cli-attach] (supports `--observer` and `--raw`), and detach from a TUI session without stopping it via [`/detach`][commands-detach].

Auto-started daemons exit automatically after `[daemon].idle_timeout_secs` (default `1800`, or `0` to disable idle exit) once the idle predicate holds continuously across connected client sockets, live sessions, and active standing hooks (while `daemon/status` reports `attachedClients` as connected clients attached to at least one live session):

```text
connected_clients == 0 && live_sessions == 0 && active_standing_hooks == 0
```

Background plugin work and explicit startup affect how long a daemon stays running:

- **Standing hooks**: Plugins with active standing hooks, such as [`ox-plugin-schedule`][Schedule Plugin] with armed timers or [`ox-plugin-goal`][Goal Plugin] with active goals in live sessions, report active work so an auto-started daemon stays alive while background work is armed. `ox-plugin-goal` pauses active goals on session close and starts with zero standing state on restart so stale goal files never block idle shutdown.
- **On-demand hydration**: When a scheduled prompt targets a stopped persisted session, the daemon hydrates that session on demand, runs and persists the turn, and closes the worker once it is idle and detached so the daemon can still idle-exit afterward.
- **Client promotion**: If a client attaches before a hydrated worker exits, the daemon promotes it to a persistent live session.
- **Skipped sessions**: Archived sessions and sessions whose working directory no longer exists are skipped.
- **Explicit daemons**: Explicitly started daemons (`ox daemon start` or supervised foreground instances) do not idle-exit.

## Detached Permission Policy

When a live daemon session has zero interactive clients attached (for example after `/detach` or `ox run --detach`), `[daemon].detached_permission_policy` controls incoming permission and interactive user-input (elicitation) prompts:

| Policy             | Behavior                                                                                                                                                       |
| ------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `"park"` (default) | Holds the prompt until an interactive client attaches (`ox attach <session-id>` or `/resume`) or `detached_permission_timeout_secs` elapses, then fails closed |
| `"deny"`           | Immediately denies permission requests and cancels elicitations while detached                                                                                 |

`detached_permission_timeout_secs` defaults to `0` (waits indefinitely while parked). Set a positive number of seconds to fail closed after a bounded wait.

## Plugin Hosting and Workspace Pooling

The daemon splits out-of-process plugins into these hosting tiers:

### Daemon-Global Singletons

Official plugins `compaction`, `memory`, `schedule`, `stats`, and `auth-*` plugins start once per daemon and serve every workspace, preventing duplicate cron execution and redundant processes.

The daemon sets `OX_SCHEDULE_SCOPE=global` by default when spawning `schedule` (unless overridden in `[[plugins]].env`) so one timer loop tracks and fires schedules across all workspaces regardless of the daemon's startup directory. Standalone `ox acp` keeps `schedule` workspace-scoped per working directory.

### Workspace-Scoped Plugin Pool

All other [official][Official Plugins] and custom plugins are pooled per workspace and run with the workspace directory as their working directory.

Pooled instances are isolated by workspace path, trust status, and effective sandbox, plugin, and hook configuration. Concurrent sessions sharing the same workspace and effective configuration reuse one pooled instance, which shuts down after going idle with no active sessions or standing hooks.

## Client-Side `/login`

In daemon-attached TUI sessions, `/login` runs client-side in the local terminal process (like [`ox auth`][cli-auth]) so OAuth loopback callbacks, browser launches, and login challenge notices stay bound to the user's desktop session.

- **Shared token store**: Credentials write atomically to the shared token store (such as `$XDG_STATE_HOME/ox/openai-auth.json` for [`ox-plugin-auth-openai`][OpenAI Auth Plugin]).
- **Immediate propagation**: Client-side `/login` and `ox auth logout` take effect on the next provider request for all sessions sharing that provider / account key without restarting the daemon.
- **Local logout**: Logging out clears stored credentials immediately without remote OAuth revocation.

## Workspace Trust

- **Interactive TUI**: Opening an untrusted workspace with built-in project-local files in `ox chat` displays the trust confirmation modal in both standalone and daemon-backed sessions, saving approvals to `$XDG_STATE_HOME/ox/trusted.toml`.
- **Non-interactive sessions**: `ox run`, `ox acp --daemon`, and detached sessions skip project-local resources on untrusted workspaces unless the root is listed in `trusted.toml` or the daemon was started with `ox daemon start --trust` / `ox daemon restart --trust`.
- **Client isolation**: Forced daemon client invocations reject `--trust` so one client cannot widen trust for other workspaces served by the shared daemon (see [Project Trust]).

## Service Supervision

For persistent background supervision using `ox daemon start --foreground`, copy and adapt the provided templates:

- **Linux (`systemd --user`)**: [`contrib/daemon/ox-daemon.service`][daemon-systemd]
- **macOS (`launchd`)**: [`contrib/daemon/com.oxide-code.ox-daemon.plist`][daemon-launchd]

[cli-attach]: cli.md#ox-attach
[cli-auth]: cli.md#ox-auth
[cli-daemon]: cli.md#ox-daemon
[commands-detach]: ../tui/commands.md#slash-commands
[configuration-daemon]: configuration.md#daemon
[daemon-launchd]: ../../../contrib/daemon/com.oxide-code.ox-daemon.plist
[daemon-systemd]: ../../../contrib/daemon/ox-daemon.service
[Goal Plugin]: ../../../plugins/ox-plugin-goal/README.md
[Logging]: cli.md#logging
[Official Plugins]: ../plugins/index.md
[OpenAI Auth Plugin]: ../../../plugins/ox-plugin-auth-openai/README.md
[Project Trust]: trust.md
[Schedule Plugin]: ../../../plugins/ox-plugin-schedule/README.md
[Sessions]: sessions.md
