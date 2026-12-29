# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0] - 2026-12-29

### Highlights

- Local `ox`, `ox chat`, and `ox run` sessions now route through `ox daemon` automatically by default via `[daemon].enabled = "auto"`, pairing with full interactive TUI daemon integration including `/detach`, live `/resume` badges, TTY `ox attach`, interactive `PluginView` overlays, `!cmd` context injection, daemon `/model` and `/doctor`, and strict `OX_CONFIG` and `Continue untrusted` boundary enforcement.
- Pluggable provider authentication arrives across `ox-protocol`, `ox-core`, `ox auth`, and interactive `/login`, shipping with the out-of-process `ox-plugin-auth-openai` plugin for OpenAI ChatGPT / Codex OAuth 2.0 + PKCE and headless device-code login with live cross-process credential updates and deduplicated HTTP 401 refresh retries.
- New official plugins build on additive `host/standing_state`, `host/notice`, and `host/enqueue_prompt` primitives: `ox-plugin-goal` adds autonomous goal loops and opt-in completeness gates via `/goal`, and `ox-plugin-schedule` adds daemon-global timers and timezone-aware cron schedules via `/schedule` with on-demand hydration of stopped sessions.
- Execution concurrency and responsiveness step forward with contiguous parallel waves for read-only tool calls, concurrent NDJSON request dispatch and cancellation in `ox-plugin-mcp`, parallel plugin startup and `ox doctor` probing, and non-blocking `SessionStore` SQLite offloading.
- Interactive TUI workflows expand with in-place focusable subagent sessions, a themed workspace trust confirmation modal, calendar and Wrapped `/stats` reports with HTML / JSON / Markdown export, and the bundled `essentials` resource package from `hakulab/plugins`.

### Added

- _(daemon,tui,acp)_ Integrate the interactive TUI with `ox daemon` over Unix sockets, adding `/detach`, live session badges in `/resume`, TTY TUI launching in `ox attach [session-id]` with `--raw` and `--observer` modes, interactive `PluginView` overlays via `_session/invoke_plugin_command`, `!cmd` shell context injection via `_session/inject_context`, daemon-advertised slash commands, welcome-banner daemon badge and plugin / skill counts, `ox doctor` daemon diagnostics, `systemd` and `launchd` templates under `contrib/daemon/`, and private `_session/rewind`, `_session/compact`, `_session/btw`, `_session/detach_task`, and `_session/context_metadata` RPCs alongside `session/fork` `readOnly` support ([#2024](https://github.com/hakulab/oxide-code/pull/2024), [#2031](https://github.com/hakulab/oxide-code/pull/2031), [#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2043](https://github.com/hakulab/oxide-code/pull/2043), [#2049](https://github.com/hakulab/oxide-code/pull/2049), [#2080](https://github.com/hakulab/oxide-code/pull/2080), [#2082](https://github.com/hakulab/oxide-code/pull/2082), [#2083](https://github.com/hakulab/oxide-code/pull/2083), [#2084](https://github.com/hakulab/oxide-code/pull/2084))
- _(auth,plugins,tui)_ Add vendor-neutral provider authentication plugin RPCs covering `auth/resolve`, `auth/login`, `auth/status`, `auth/logout`, and `auth/challenge`, `auth_plugin` / `auth_account` / `wire_hints` provider config with deduplicated HTTP 401 refresh retries, `ox auth login|status|logout`, and interactive TUI `/login [provider] [--device] [--no-browser]` working across standalone and daemon-attached sessions ([#2039](https://github.com/hakulab/oxide-code/pull/2039), [#2041](https://github.com/hakulab/oxide-code/pull/2041), [#2045](https://github.com/hakulab/oxide-code/pull/2045), [#2047](https://github.com/hakulab/oxide-code/pull/2047), [#2112](https://github.com/hakulab/oxide-code/pull/2112))
- _(plugins)_ Add the official out-of-process `ox-plugin-auth-openai` plugin for OpenAI ChatGPT / Codex OAuth 2.0 + PKCE with loopback callback, automatic headless device-code fallback on SSH or occupied ports, file-locked `0600` credential storage at `$XDG_STATE_HOME/ox/openai-auth.json`, serialized refresh-token rotation, live disk reads across daemon sessions without restart, cancellable lock waits, and automatic enablement when referenced by a provider ([#2042](https://github.com/hakulab/oxide-code/pull/2042), [#2045](https://github.com/hakulab/oxide-code/pull/2045), [#2046](https://github.com/hakulab/oxide-code/pull/2046), [#2077](https://github.com/hakulab/oxide-code/pull/2077), [#2109](https://github.com/hakulab/oxide-code/pull/2109), [#2113](https://github.com/hakulab/oxide-code/pull/2113))
- _(protocol,core,tui)_ Add strictly additive `host/standing_state`, `host/notice`, and `host/enqueue_prompt` host callbacks, `PluginCapabilities.standing_hooks`, bounded `HookInput.recent_messages` on `Stop` hooks, `SessionEnd` `reason = "close"` tagging, daemon workspace retention while standing hooks remain active, standalone `host/enqueue_prompt` wiring, and `NoticeSeverity::Accent` with live elapsed timers and a `[chrome.accent]` theme slot in `ox-tui` ([#2027](https://github.com/hakulab/oxide-code/pull/2027), [#2033](https://github.com/hakulab/oxide-code/pull/2033), [#2036](https://github.com/hakulab/oxide-code/pull/2036), [#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2101](https://github.com/hakulab/oxide-code/pull/2101))
- _(plugins)_ Add the official `ox-plugin-goal` plugin for autonomous multi-round goal loops and opt-in single-turn completeness gates with `/goal`, deferred `goal_status` / `goal_update` / `goal_report` tools, the bundled `goal` skill, per-session `0600` state persistence, non-weakening `.ox/goal.toml` budget overlays, automatic pause on explicit root-session close, and restart-safe standing-state tracking ([#2029](https://github.com/hakulab/oxide-code/pull/2029), [#2037](https://github.com/hakulab/oxide-code/pull/2037), [#2101](https://github.com/hakulab/oxide-code/pull/2101), [#2116](https://github.com/hakulab/oxide-code/pull/2116))
- _(plugins,daemon)_ Add the official `ox-plugin-schedule` plugin for interval, one-shot, and 5-field timezone-aware cron schedules with `/schedule`, session-scoped `schedule_create` / `schedule_list` / `schedule_cancel` tools, misfire skip protection, file-locked `0600` persistence, daemon-global singleton pooling (`OX_SCHEDULE_SCOPE=global`), and on-demand hydration of stopped persisted sessions with atomic idle-detached auto-close ([#2030](https://github.com/hakulab/oxide-code/pull/2030), [#2037](https://github.com/hakulab/oxide-code/pull/2037), [#2105](https://github.com/hakulab/oxide-code/pull/2105))
- _(core,protocol,tui)_ Execute contiguous runs of `parallel_safe` read-only tool calls concurrently (unbounded by default with optional `max_parallel_tool_calls` cap), additive `ToolDefinition::parallel_safe`, deterministic sequential pre-flight / permission / commit ordering, and preserved multi-tool `Running {count} tools...` activity status in `ox-tui` ([#2099](https://github.com/hakulab/oxide-code/pull/2099), [#2104](https://github.com/hakulab/oxide-code/pull/2104), [#2120](https://github.com/hakulab/oxide-code/pull/2120))
- _(mcp)_ Upgrade `ox-plugin-mcp` to concurrent NDJSON request dispatch with `$/cancelRequest` support (`capabilities.cancellation = true`), overlapped `tools/list` and `prompts/list` discovery, `annotations.readOnlyHint` propagation to `parallel_safe`, sibling-safe HTTP reconnects, and cancellable management commands and token-store locks ([#2106](https://github.com/hakulab/oxide-code/pull/2106), [#2109](https://github.com/hakulab/oxide-code/pull/2109), [#2113](https://github.com/hakulab/oxide-code/pull/2113))
- _(tui,core,acp)_ Support focusing subagent sessions in place inside the main TUI viewport with clickable `Root` breadcrumbs, persisted history hydration, target-scoped permission caches and unfocused `[! perm]` badges, and live message / steering submission for local subagents ([#2034](https://github.com/hakulab/oxide-code/pull/2034))
- _(stats)_ Expand `/stats` with `90d`, calendar month (`YYYY-MM`), calendar year (`YYYY`), and custom (`YYYY-MM-DD..YYYY-MM-DD`) ranges, `Providers`, `Projects`, and `Subagents` tabs, `Active time` and `Peak hour` highlights, local activity rhythm charts, calendar-aware Wrapped HTML reports, and `/stats report --format html|json|md` export ([#2022](https://github.com/hakulab/oxide-code/pull/2022), [#2026](https://github.com/hakulab/oxide-code/pull/2026))
- _(packages)_ Bundle the `essentials` resource package from `hakulab/plugins` alongside `packages/default` in Nix, Home Manager (adding `programs.oxide-code.resourcePackages`), and release archives, with package reference documentation in `docs/reference/extensions/packages.md` and automated bundled-resource smoke verification ([#2053](https://github.com/hakulab/oxide-code/pull/2053), [#2098](https://github.com/hakulab/oxide-code/pull/2098))

### Changed

- _(guard,ox)_ Auto-enable `ox-plugin-guard` by default with `[file_edits]` (protecting `**/.git/config` in `ask_paths`) and `[auto_classifier]` active out of the box so sessions start in `Auto` mode with zero-prompt workspace edits and sandboxed development commands, preserve Layer 0 `[auto_classifier]` defaults across partial Layer 1 overrides, and degrade to `Manual` mode when `[auto_classifier]` is disabled while keeping `[file_edits]` active ([#2121](https://github.com/hakulab/oxide-code/pull/2121))
- _(daemon,ox)_ Default `[daemon].enabled` to `"auto"` with backward compatibility for `true` and `false`, routing local interactive `ox` / `ox chat` and `ox run` invocations through `ox daemon` automatically while staying standalone in CI environments, for `ox acp`, with standalone-only flags, or when `--no-daemon` / `OX_NO_DAEMON=1` is set ([#2043](https://github.com/hakulab/oxide-code/pull/2043))
- _(session,tui,daemon)_ Differentiate `/quit` from `/detach` in daemon mode via `session/close` with `ifLastClient: true`, closing the session when you are the sole attached client and detaching with a remaining-client notice when other clients remain attached, while `/detach`, observers, and `SIGTERM` detach without closing ([#2078](https://github.com/hakulab/oxide-code/pull/2078))
- _(tui,ox)_ Replace the raw stderr `[y/N]` workspace trust prompt with a themed TUI confirmation modal shared by standalone and daemon-backed `ox chat` sessions, defaulting to `Continue untrusted` and persisting approval only on explicit trust ([#2044](https://github.com/hakulab/oxide-code/pull/2044), [#2047](https://github.com/hakulab/oxide-code/pull/2047))
- _(cli,daemon)_ Accept `--config` (`OX_CONFIG`) as a global CLI flag across subcommands, make `ox attach [session-id]` auto-attach when one live daemon session exists or list candidates when multiple are running, and format `ox daemon status` with human-readable uptime and `~`-abbreviated `cwd` ([#2082](https://github.com/hakulab/oxide-code/pull/2082))
- _(workspace,doctor,session)_ Parallelize strict plugin startup, `prompt/sections` collection, and `ox doctor` plugin probing while preserving config order, and offload blocking `SessionStore` SQLite operations off Tokio async worker threads ([#2097](https://github.com/hakulab/oxide-code/pull/2097), [#2100](https://github.com/hakulab/oxide-code/pull/2100), [#2102](https://github.com/hakulab/oxide-code/pull/2102))
- _(tui)_ Format permission modal arguments concisely and display compact `/<skill>` prompts in user bubbles ([#2080](https://github.com/hakulab/oxide-code/pull/2080))
- _(tools)_ Omit `invoke_subagent` from the tool registry when no `subagent.profiles` are configured ([#2079](https://github.com/hakulab/oxide-code/pull/2079))
- _(docs)_ Extract `docs/reference/core/daemon.md`, update getting-started, session, and plugin configuration docs for auto daemon mode and OpenAI OAuth, and refresh `v0.4.0` performance benchmarks in `docs/reference/core/performance.md` and `docs/assets/social-preview.svg` ([#2051](https://github.com/hakulab/oxide-code/pull/2051), [#2114](https://github.com/hakulab/oxide-code/pull/2114))

### Fixed

- _(daemon,acp)_ Harden daemon lifecycle, routing, and isolation: replace blocking client writes with non-blocking fanout and full-channel eviction, wait for foreground cleanup and PID exit before socket unlink on `ox daemon stop`, close non-detached `ox run --daemon` sessions on all exit paths, detect `OX_CONFIG` mismatches via `daemon/status`, enforce deny-only `untrusted` boundaries even against `--trust` daemons, re-resolve per-`cwd` workspace config in standalone `ox acp`, dynamically advertise late-attaching client capabilities, release leases after `SessionEnd` hooks, and exit `ox acp --daemon` promptly when the daemon closes ([#2038](https://github.com/hakulab/oxide-code/pull/2038), [#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2081](https://github.com/hakulab/oxide-code/pull/2081), [#2088](https://github.com/hakulab/oxide-code/pull/2088), [#2112](https://github.com/hakulab/oxide-code/pull/2112))
- _(tui,daemon)_ Populate `/model` in daemon mode from daemon-advertised options with fail-fast handshake errors, enable `/doctor` in daemon chat and `ox attach`, preserve authoritative daemon `/compact` summaries, send `session/cancel` on `Ctrl+C` for re-attached active turns, detach on `/clear` and `/new` under `--no-session`, propagate lazy `session/new` options and `/side` fork bindings, close forked daemon side-chat sessions on close / replace / clear / quit / cancelled fork, omit `(0 messages)` from the side-chat fork divider when local history is empty, and handle multi-byte UTF-8 boundaries in plugin view tab lines ([#2080](https://github.com/hakulab/oxide-code/pull/2080), [#2082](https://github.com/hakulab/oxide-code/pull/2082), [#2110](https://github.com/hakulab/oxide-code/pull/2110), [#2116](https://github.com/hakulab/oxide-code/pull/2116))
- _(goal,plugins,daemon)_ Harden autonomous goal loops and daemon defaults: enqueue multi-round `/goal` continuations via `host/enqueue_prompt` (`steer_if_busy: false`) to avoid tripping `max_stop_blocks`, retry transient verifier errors with exponential backoff in `ox-plugin-goal`, raise `[daemon].idle_timeout_secs` default to `1800`, `detached_permission_timeout_secs` to `0` (indefinite park), and workspace plugin pool idle TTL to 15 minutes, and tune `ox-plugin-tools`, `ox-plugin-guard`, `ox-plugin-mcp`, and `ox-plugin-schedule` defaults for long-running sessions ([#2119](https://github.com/hakulab/oxide-code/pull/2119))
- _(core)_ Harden long-running autonomous sessions: recover auto-compaction from transient failures after a 60s cooldown (raising default `[compaction].max_attempts` to `5` and max retry backoff to `30s`), raise default provider `max_retries` to `8` with jittered backoff up to `60s`, honor `Retry-After` up to `120s`, enforce a `180s` per-chunk stream idle read timeout, allow up to 5 consecutive plugin restarts with a `60s` healthy-uptime counter reset, and raise the Anthropic fallback output token limit to `32768` ([#2120](https://github.com/hakulab/oxide-code/pull/2120))
- _(session)_ Migrate the `archived_at` column and index on existing `sessions.db` databases with read-only legacy compatibility, and materialize effective `archived_at` onto direct children before deleting or pruning archived parent sessions ([#2079](https://github.com/hakulab/oxide-code/pull/2079), [#2112](https://github.com/hakulab/oxide-code/pull/2112))
- _(core,plugins)_ Reject invalid path, query, and fragment characters in Gemini model identifiers, prevent disconnecting plugins from clearing replacement state during `/plugins reload`, preserve subagent promotion event ordering, and terminate adopted child processes cleanly on cancellation in `ox-plugin-tools` ([#2038](https://github.com/hakulab/oxide-code/pull/2038), [#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2109](https://github.com/hakulab/oxide-code/pull/2109), [#2112](https://github.com/hakulab/oxide-code/pull/2112))
- _(packages,cli)_ Deduplicate bundled packages by name across discovery layers, include provider aliases in auth-required errors, and list available model keys on unknown `-m` / `--model` errors ([#2082](https://github.com/hakulab/oxide-code/pull/2082))
- _(tui)_ Decompose unbound `Alt+Ctrl+<char>` events into `Esc` followed by `Ctrl+<char>` on legacy terminals while preserving explicit `Ctrl+Alt` bindings, and skip illegal XML 1.0 control characters in `ox-tui-svg` exports ([#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2085](https://github.com/hakulab/oxide-code/pull/2085))

[0.4.0]: https://github.com/hakulab/oxide-code/compare/v0.3.0...v0.4.0

## [0.4.0-alpha.2] - 2026-12-28

### Highlights

- Daemon-backed TUI sessions close key interactive gaps with standalone mode, adding interactive `PluginView` overlays via `_session/invoke_plugin_command`, `!cmd` shell context injection via `_session/inject_context`, a daemon-backed `/model` picker, a welcome-banner daemon badge, and `/doctor` diagnostics across both `ox` and `ox attach`.
- Daemon session lifecycle and security boundaries tighten: `/quit` now closes a session when you are the sole attached client and detaches when other clients remain, `OX_CONFIG` mismatches fall back to standalone in `auto` mode or error with restart guidance, and choosing `Continue untrusted` enforces an untrusted boundary even against a `--trust` daemon.
- CLI, auth, session, and terminal ergonomics improve with global `--config` across subcommands, single-session auto-attach in `ox attach`, live cross-process OpenAI OAuth credential updates without daemon restarts, `archived_at` SQLite schema migration, and `Esc` + `Ctrl+<char>` key recovery on legacy VT terminals.

### Added

- _(daemon,tui,acp)_ Support interactive `PluginView` overlays in daemon mode via the additive `_session/invoke_plugin_command` RPC for both interactive and read-only observer clients, with plugin metadata on `available_commands_update`, debounced resize refreshes, manifest reloads, and private responses that leave shared history untouched ([#2084](https://github.com/hakulab/oxide-code/pull/2084))
- _(session,tui,daemon)_ Forward `!cmd` shell output into daemon sessions via the private `_session/inject_context` RPC with SQLite persistence, event replay, and observer / active-turn guards, while keeping `!!cmd` local-only ([#2083](https://github.com/hakulab/oxide-code/pull/2083))

### Changed

- _(session,tui,daemon)_ Differentiate `/quit` from `/detach` in daemon mode via `session/close` with `ifLastClient: true`, closing the session when you are the sole attached client and detaching with a remaining-client notice when other clients remain attached, while `/detach`, observers, and `SIGTERM` detach without closing ([#2078](https://github.com/hakulab/oxide-code/pull/2078))
- _(cli)_ Accept `--config` (`OX_CONFIG`) as a global CLI flag across subcommands ([#2082](https://github.com/hakulab/oxide-code/pull/2082))
- _(cli,daemon)_ Make `ox attach [session-id]` optional so it auto-attaches when one live daemon session exists or lists candidates when multiple are running, and format `ox daemon status` with human-readable uptime and `~`-abbreviated `cwd` ([#2082](https://github.com/hakulab/oxide-code/pull/2082))
- _(tui)_ Show a `● daemon` (`daemon` in ASCII mode) badge in the welcome banner when connected to a daemon, format permission modal arguments concisely, and display compact `/<skill>` prompts in user bubbles ([#2080](https://github.com/hakulab/oxide-code/pull/2080))
- _(tools)_ Omit `invoke_subagent` from the tool registry when no `subagent.profiles` are configured ([#2079](https://github.com/hakulab/oxide-code/pull/2079))

### Fixed

- _(daemon)_ Detect `OX_CONFIG` mismatches against a running daemon via `configPath` in `daemon/status`, warning and falling back to standalone in `auto` mode or failing with restart guidance when daemon mode is forced ([#2081](https://github.com/hakulab/oxide-code/pull/2081))
- _(daemon)_ Enforce an untrusted workspace boundary when selecting `Continue untrusted` via a deny-only `untrusted` session parameter, even against a daemon started with `--trust` ([#2081](https://github.com/hakulab/oxide-code/pull/2081))
- _(tui,daemon)_ Populate `/model` in daemon mode from daemon-advertised model options with confirmed runtime switches, and fail fast on daemon handshake option errors ([#2080](https://github.com/hakulab/oxide-code/pull/2080))
- _(tui,daemon)_ Enable `/doctor` diagnostics in daemon-backed chat and `ox attach` ([#2082](https://github.com/hakulab/oxide-code/pull/2082))
- _(packages)_ Deduplicate bundled packages by name across discovery layers so higher-precedence layers override lower ones ([#2082](https://github.com/hakulab/oxide-code/pull/2082))
- _(cli)_ Include provider aliases in auth-required errors and list available model keys on unknown `-m` / `--model` errors ([#2082](https://github.com/hakulab/oxide-code/pull/2082))
- _(auth)_ Read the disk token store directly in `ox-plugin-auth-openai` so client-side `/login` and `ox auth logout` take effect on the next provider request across daemon-hosted sessions without restarting the daemon ([#2077](https://github.com/hakulab/oxide-code/pull/2077))
- _(session)_ Migrate the `archived_at` column and index on existing `sessions.db` databases with read-only compatibility for pre-`archived_at` schemas ([#2079](https://github.com/hakulab/oxide-code/pull/2079))
- _(tui)_ Decompose unbound `Alt+Ctrl+<char>` events into `Esc` followed by `Ctrl+<char>` so rapid `Esc` then `Ctrl+U` works on legacy terminals without Kitty keyboard enhancement while preserving explicit `Ctrl+Alt` bindings ([#2085](https://github.com/hakulab/oxide-code/pull/2085))

[0.4.0-alpha.2]: https://github.com/hakulab/oxide-code/compare/v0.4.0-alpha.1...v0.4.0-alpha.2

## [0.4.0-alpha.1] - 2026-12-27

### Highlights

- Local `ox`, `ox chat`, and `ox run` sessions now route through `ox daemon` automatically by default via `[daemon].enabled = "auto"`, pairing with interactive TUI daemon integration including `/detach`, live session badges in `/resume`, and TTY TUI attachment via `ox attach`, while staying standalone in CI, for `ox acp`, or with `--no-daemon` / `OX_NO_DAEMON=1`.
- Pluggable provider authentication arrives across `ox-protocol`, `ox-core`, the `ox auth` CLI, and interactive `/login`, shipping with the out-of-process `ox-plugin-auth-openai` plugin for OpenAI ChatGPT / Codex OAuth 2.0 + PKCE and headless device-code login in both standalone and daemon-backed sessions.
- New official plugins build on additive `host/standing_state`, `host/notice`, and `host/enqueue_prompt` primitives: `ox-plugin-goal` adds opt-in autonomous goal loops and completeness gates via `/goal`, and `ox-plugin-schedule` adds daemon-global timers and timezone-aware cron schedules via `/schedule`.
- Interactive TUI workflows expand with in-place focusable subagent sessions featuring breadcrumb navigation and target-scoped permissions, a themed TUI workspace trust modal, calendar and Wrapped `/stats` reports with HTML / JSON / Markdown export, and the bundled `essentials` resource package from `hakulab/plugins`.

### Added

- _(daemon,tui,acp)_ Integrate the interactive TUI with `ox daemon` over Unix sockets, adding `/detach`, daemon-safe quit semantics that leave running turns alive, live session badges in `/resume`, TTY TUI launching in `ox attach <session-id>` with `--raw` and `--observer` modes, daemon-advertised slash command forwarding, welcome-banner plugin and skill counts, `ox doctor` daemon diagnostics, `systemd` and `launchd` templates under `contrib/daemon/`, and private `_session/rewind`, `_session/compact`, `_session/btw`, `_session/detach_task`, and `_session/context_metadata` RPCs alongside `session/fork` `readOnly` support ([#2024](https://github.com/hakulab/oxide-code/pull/2024), [#2031](https://github.com/hakulab/oxide-code/pull/2031), [#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2043](https://github.com/hakulab/oxide-code/pull/2043), [#2049](https://github.com/hakulab/oxide-code/pull/2049))
- _(auth,plugins,tui)_ Add vendor-neutral provider authentication plugin RPCs covering `auth/resolve`, `auth/login`, `auth/status`, `auth/logout`, and `auth/challenge`, `auth_plugin` / `auth_account` / `wire_hints` provider config with HTTP 401 refresh retries, `ox auth login|status|logout`, and interactive TUI `/login [provider] [--device] [--no-browser]` working across standalone and daemon-attached sessions ([#2039](https://github.com/hakulab/oxide-code/pull/2039), [#2041](https://github.com/hakulab/oxide-code/pull/2041), [#2045](https://github.com/hakulab/oxide-code/pull/2045), [#2047](https://github.com/hakulab/oxide-code/pull/2047))
- _(plugins)_ Add the official out-of-process `ox-plugin-auth-openai` plugin for OpenAI ChatGPT / Codex OAuth 2.0 + PKCE with loopback callback, automatic headless device-code fallback on SSH or occupied ports, file-locked `0600` credential storage at `$XDG_STATE_HOME/ox/openai-auth.json`, serialized refresh-token rotation, and automatic enablement when referenced by a provider ([#2042](https://github.com/hakulab/oxide-code/pull/2042), [#2045](https://github.com/hakulab/oxide-code/pull/2045), [#2046](https://github.com/hakulab/oxide-code/pull/2046))
- _(protocol,core,tui)_ Add strictly additive `host/standing_state`, `host/notice`, and `host/enqueue_prompt` host callbacks, `PluginCapabilities.standing_hooks`, bounded `HookInput.recent_messages` on `Stop` hooks, daemon workspace retention while standing hooks remain active, standalone `host/enqueue_prompt` wiring, and `NoticeSeverity::Accent` with live elapsed timers and a `[chrome.accent]` theme slot in `ox-tui` ([#2027](https://github.com/hakulab/oxide-code/pull/2027), [#2033](https://github.com/hakulab/oxide-code/pull/2033), [#2036](https://github.com/hakulab/oxide-code/pull/2036), [#2040](https://github.com/hakulab/oxide-code/pull/2040))
- _(plugins)_ Add the official opt-in `ox-plugin-goal` plugin for autonomous multi-round goal loops and single-turn completeness gates with `/goal`, deferred `goal_status` / `goal_update` / `goal_report` tools, the bundled `goal` skill, per-session `0600` state persistence, and non-weakening `.ox/goal.toml` budget overlays ([#2029](https://github.com/hakulab/oxide-code/pull/2029), [#2037](https://github.com/hakulab/oxide-code/pull/2037))
- _(plugins)_ Add the official daemon-global `ox-plugin-schedule` plugin for interval, one-shot, and 5-field timezone-aware cron schedules with `/schedule`, session-scoped `schedule_create` / `schedule_list` / `schedule_cancel` tools, misfire skip protection, workspace isolation, and file-locked `0600` persistence ([#2030](https://github.com/hakulab/oxide-code/pull/2030), [#2037](https://github.com/hakulab/oxide-code/pull/2037))
- _(tui,core,acp)_ Support focusing subagent sessions in place inside the main TUI viewport with clickable `Root` breadcrumbs, persisted history hydration, target-scoped permission caches and unfocused `[! perm]` badges, and live message / steering submission for local subagents ([#2034](https://github.com/hakulab/oxide-code/pull/2034))
- _(stats)_ Expand `/stats` with `90d`, calendar month (`YYYY-MM`), calendar year (`YYYY`), and custom (`YYYY-MM-DD..YYYY-MM-DD`) ranges, `Providers`, `Projects`, and `Subagents` tabs, `Active time` and `Peak hour` highlights, local activity rhythm charts, calendar-aware Wrapped HTML reports, and `/stats report --format html|json|md` export ([#2022](https://github.com/hakulab/oxide-code/pull/2022), [#2026](https://github.com/hakulab/oxide-code/pull/2026))
- _(packages)_ Bundle the `essentials` resource package from `hakulab/plugins` alongside `packages/default` in Nix, Home Manager (adding `programs.oxide-code.resourcePackages`), and release archives, with package reference documentation in `docs/reference/extensions/packages.md` ([#2053](https://github.com/hakulab/oxide-code/pull/2053))

### Changed

- _(daemon,ox)_ Default `[daemon].enabled` to `"auto"` with backward compatibility for `true` and `false`, routing local interactive `ox` / `ox chat` and `ox run` invocations through `ox daemon` automatically while staying standalone in CI environments, for `ox acp`, with standalone-only flags, or when `--no-daemon` / `OX_NO_DAEMON=1` is set ([#2043](https://github.com/hakulab/oxide-code/pull/2043))
- _(tui,ox)_ Replace the raw stderr `[y/N]` workspace trust prompt with a themed TUI confirmation modal shared by standalone and daemon-backed `ox chat` sessions, defaulting to `Continue untrusted` and persisting approval only on explicit trust ([#2044](https://github.com/hakulab/oxide-code/pull/2044), [#2047](https://github.com/hakulab/oxide-code/pull/2047))
- _(docs)_ Extract a dedicated `docs/reference/core/daemon.md` reference and update getting-started, session, and plugin configuration docs for auto daemon mode and OpenAI OAuth ([#2051](https://github.com/hakulab/oxide-code/pull/2051))

### Fixed

- _(acp,daemon)_ Replace blocking sequential client writes in `ox-daemon` with non-blocking fanout and full-channel eviction, run session shutdown on all creation and lease failure paths, dynamically advertise late-attaching client capabilities, release session leases after `SessionEnd` hooks before replying to `session/close`, and exit `ox acp --daemon` promptly when the daemon closes while stdin remains open ([#2038](https://github.com/hakulab/oxide-code/pull/2038), [#2040](https://github.com/hakulab/oxide-code/pull/2040))
- _(core)_ Reject invalid path, query, and fragment characters in Gemini model identifiers ([#2038](https://github.com/hakulab/oxide-code/pull/2038))
- _(ox)_ Prevent a disconnecting plugin instance from clearing active standing-hook, background task, or notice state owned by its replacement during `/plugins reload` ([#2040](https://github.com/hakulab/oxide-code/pull/2040))
- _(tui)_ Skip illegal XML 1.0 control characters in `ox-tui-svg` exports ([#2040](https://github.com/hakulab/oxide-code/pull/2040))

[0.4.0-alpha.1]: https://github.com/hakulab/oxide-code/compare/v0.3.0...v0.4.0-alpha.1

## [0.3.0] - 2026-12-26

### Highlights

- OS-level sandboxing (`[sandbox]`, enabled by default) enforces workspace write containment and sensitive-path read protection across `bash` and file tools using macOS Seatbelt and Linux `bwrap` / Landlock / seccomp backends, with ancestor-rename protection, `$XDG_*_HOME` path expansion, home-redacted denial hints, and unsandboxed `bash` permission escalation.
- An opt-in local session host daemon (`ox daemon`) hosts multi-client ACP and headless sessions over peer-UID-verified Unix sockets with `ox attach`, `ox run --daemon`, `ox acp --daemon`, event replay, observer isolation, and pooled workspace plugins, alongside client-first ACP capability proxying (`fs/*`, `terminal/*`, `elicitation/create`) and session-scoped `mcpServers` and background subagents.
- Interactive TUI and statusline ergonomics expand with a startup welcome screen, a searchable `/help` overlay, Focus transcript view (`Ctrl+Shift+O` / `Alt+O`), floating overlays above a stationary status row, drag-to-select copy, persistent `Ctrl+R` prompt history, unified attachment chips across composer and transcript surfaces, `Ctrl+B Ctrl+B` background task detaching, pre-edit file snapshots in `/rewind`, `/stats report` HTML analytics, and configurable multi-row statuslines with `dir`, `git`, `cost` (including `Today` spend modes), and `mode` segments.
- Remote MCP support adds OAuth 2.1 with PKCE, RFC 9728 / 8414 / 7591 discovery with loopback SSRF and `issuer` validation, non-blocking `auth_required` startup with `/mcp auth` and `ox mcp auth`, `auth_command` caching and single-flight `401` refresh, `subagent_only` tool scoping, and live `/mcp reconnect`.
- Core persistence and plugin contracts harden with `ox-protocol` v1 wire completeness and SQLite `sessions.db` / `stats.db` schema v2, adding structural compaction storage, atomic compaction commits, cumulative session cost tracking, two-stage permission evaluation with concurrent `ox-plugin-guard` dispatch and Layer 2 overlay confinement, universal tool output capping with spill-to-disk, and `stats/summary` usage queries.

### Breaking changes

- _(cli)_ Make `--config` long-only (`--config` / `OX_CONFIG`) across the CLI and reassign `-c` to `--continue`, requiring callers passing `-c <path>` to migrate to `--config <path>` or `OX_CONFIG` ([#1845](https://github.com/hakulab/oxide-code/pull/1845))
- _(tui)_ Change `/fork [turn]` to use 1-based turn indexing (`1..=N`, matching `/rewind` and `/copy code`), rejecting `/fork 0` ([#2010](https://github.com/hakulab/oxide-code/pull/2010))

### Added

#### Sandboxing, Security, and Daemon

- _(sandbox)_ Add OS-level sandboxing (`[sandbox]`, enabled by default) across `bash` and file tools:

  - Enforce workspace write containment and sensitive-path read protection via macOS Seatbelt and Linux `bwrap` / Landlock / seccomp backends with `linux_backend = "auto" | "landlock" | "bwrap"`, an `ox --sandbox-exec` trampoline, `ox doctor` backend checks, and bundled Linux `bubblewrap` in the Nix runtime wrapper ([#1786](https://github.com/hakulab/oxide-code/pull/1786), [#1852](https://github.com/hakulab/oxide-code/pull/1852), [#1858](https://github.com/hakulab/oxide-code/pull/1858), [#1932](https://github.com/hakulab/oxide-code/pull/1932))
  - Add ancestor-rename protection for read-only and denied paths, `$XDG_*_HOME` path expansion, and home-redacted denial diagnostics on foreground and background `bash` failures ([#1894](https://github.com/hakulab/oxide-code/pull/1894), [#1935](https://github.com/hakulab/oxide-code/pull/1935), [#1956](https://github.com/hakulab/oxide-code/pull/1956), [#2000](https://github.com/hakulab/oxide-code/pull/2000))
  - Escalate unsandboxed `bash` calls (`sandbox: false`, requiring a `reason`) through permission prompts with separate session-cache keys ([#1858](https://github.com/hakulab/oxide-code/pull/1858))

- _(daemon,acp)_ Add an opt-in local session host daemon via `ox daemon start|stop|status|restart`, `ox attach <session-id> [--observer]`, `ox run --daemon`, `ox acp --daemon`, and `[daemon]` config:

  - Serve multi-client ACP and headless sessions over peer-UID-verified Unix sockets with event replay, observer mutation guards, and serialized `session/load` / `session/resume` activation ([#1881](https://github.com/hakulab/oxide-code/pull/1881), [#1958](https://github.com/hakulab/oxide-code/pull/1958), [#2000](https://github.com/hakulab/oxide-code/pull/2000), [#2007](https://github.com/hakulab/oxide-code/pull/2007))
  - Pool workspace plugins with idle eviction and enforce daemon client trust-boundary flag checks ([#2007](https://github.com/hakulab/oxide-code/pull/2007))

- _(permissions,guard)_ Expand permission evaluation and `ox-plugin-guard` execution:

  - Split `PermissionRequest` evaluation into `Policy` and `Classifier` stages around the session permission cache, let `Auto`-mode classifiers evaluate unsandboxed `bash` calls against `reason`, and honor configured initial session modes ([#1937](https://github.com/hakulab/oxide-code/pull/1937), [#1959](https://github.com/hakulab/oxide-code/pull/1959))
  - Forward the latest user-authored turn as `prompt` with `<user_intent>` and declarative `[auto_classifier]` `environment`, `allow`, and `soft_deny` lists with `"$defaults"` expansion ([#1963](https://github.com/hakulab/oxide-code/pull/1963))
  - Add host-side `host/complete` `timeout_ms` deadlines with bidirectional cancellation, concurrent `hook/invoke` dispatch, and per-rule, per-session circuit breaking ([#1892](https://github.com/hakulab/oxide-code/pull/1892), [#1959](https://github.com/hakulab/oxide-code/pull/1959))

#### Interactive TUI and Statusline

- _(tui)_ Add startup discovery, searchable help, and Focus transcript view:

  - Add an interactive startup welcome screen (`[tui] show_welcome = true`) showing version, active model, sandbox and plugin readiness, clickable recent directory sessions, and dynamic shortcut entry points ([#1904](https://github.com/hakulab/oxide-code/pull/1904), [#1995](https://github.com/hakulab/oxide-code/pull/1995), [#2010](https://github.com/hakulab/oxide-code/pull/2010))
  - Add a searchable `/help [query]` overlay covering built-in commands, plugin commands, skills, and keybindings with direct action dispatch ([#1995](https://github.com/hakulab/oxide-code/pull/1995))
  - Add Focus transcript view (`[tui].transcript_view`, toggled via `Ctrl+Shift+O` or `Alt+O`) to collapse completed tool calls and thinking blocks into clickable summary rows while keeping running and failed tools visible, paired with `FOCUS` / `EXPANDED` badges and `[statusline.expanded] show_hint = true` ([#1966](https://github.com/hakulab/oxide-code/pull/1966), [#1996](https://github.com/hakulab/oxide-code/pull/1996), [#2010](https://github.com/hakulab/oxide-code/pull/2010))

- _(statusline,tui)_ Expand built-in statusline segments, multi-row layouts, and click actions:

  - Add built-in `dir`, `git`, `cost`, and `mode` segments with main-repo names and badges for linked Git worktrees, stale-while-revalidate Git caching with `[statusline.git].show_counts` diff counts, and configurable multi-row `[[statusline.rows]]` layouts keeping a single-row default ([#1889](https://github.com/hakulab/oxide-code/pull/1889), [#1896](https://github.com/hakulab/oxide-code/pull/1896), [#1903](https://github.com/hakulab/oxide-code/pull/1903), [#1966](https://github.com/hakulab/oxide-code/pull/1966), [#1989](https://github.com/hakulab/oxide-code/pull/1989))
  - Add `[statusline.cost].mode` supporting `session`, `today`, and `session_and_today` backed by `stats/summary` and local midnight rollover ([#2011](https://github.com/hakulab/oxide-code/pull/2011), [#2014](https://github.com/hakulab/oxide-code/pull/2014))
  - Add a composite `model + effort` pill with independent click targets and unified clickable statusline command dispatch for `/context`, `/stats`, `/model`, `/effort`, `/resume`, and `/diff` ([#1814](https://github.com/hakulab/oxide-code/pull/1814), [#1966](https://github.com/hakulab/oxide-code/pull/1966), [#1989](https://github.com/hakulab/oxide-code/pull/1989))

- _(tui,core,acp)_ Add persistent prompt history and unified attachment chips:

  - Persist per-project prompt history in `$XDG_STATE_HOME/ox/history.jsonl` (`0600`) with multiline `Ctrl+R` reverse search (`Tab` to toggle current-project vs all-projects scope) and `/history [clear [--all]]` ([#1851](https://github.com/hakulab/oxide-code/pull/1851), [#2010](https://github.com/hakulab/oxide-code/pull/2010))
  - Unify large pastes into `text/plain` `ContentBlock::Attachment` chips inserted inline at the cursor and apply unified 1-based `#1` chip formatting and styling across the composer, transcript, `/resume` preview, entry viewer, rewind view, and pending steering rows ([#1840](https://github.com/hakulab/oxide-code/pull/1840), [#1851](https://github.com/hakulab/oxide-code/pull/1851), [#2013](https://github.com/hakulab/oxide-code/pull/2013))

- _(tui)_ Add selection copy, composer modes, and transcript controls:

  - Support screen-buffer drag-to-select copy across TUI panes under mouse capture with wide CJK / emoji boundary snapping, auto-follow pause during streaming, local OS clipboard fallback alongside OSC 52, a runtime `/mouse` toggle, and `y` copy parity in `Info` and `Inspector` overlays ([#1820](https://github.com/hakulab/oxide-code/pull/1820), [#1849](https://github.com/hakulab/oxide-code/pull/1849), [#2010](https://github.com/hakulab/oxide-code/pull/2010))
  - Add shell command mode composer styling for `!` and `!!` prefixes (`SHELL` / `SHELL · LOCAL` badges), a configurable `clear-input` command (`Alt+U`) with undo preservation, `Ctrl+Enter` promotion of queued steering messages to interrupt mode, permission modal typing protection, and inline `$` / `@` completion triggers after CJK characters and punctuation ([#1816](https://github.com/hakulab/oxide-code/pull/1816), [#1818](https://github.com/hakulab/oxide-code/pull/1818), [#1837](https://github.com/hakulab/oxide-code/pull/1837), [#1882](https://github.com/hakulab/oxide-code/pull/1882), [#1897](https://github.com/hakulab/oxide-code/pull/1897), [#1982](https://github.com/hakulab/oxide-code/pull/1982), [#1996](https://github.com/hakulab/oxide-code/pull/1996))
  - Add expandable arguments on running tool calls, a clickable floating jump-to-bottom pill with unread tracking in the main transcript and Side Chat, and clickable session mode badges ([#1982](https://github.com/hakulab/oxide-code/pull/1982), [#1986](https://github.com/hakulab/oxide-code/pull/1986), [#1996](https://github.com/hakulab/oxide-code/pull/1996))

- _(stats)_ Add HTML analytics reports and usage attribution:

  - Add `/stats report [24h|7d|30d|all] [--open]` for self-contained, zero-CDN HTML reports with Catppuccin Latte / Mocha themes, inline SVG charts, a keyboard-navigable 24-week heatmap, and sortable tables ([#1783](https://github.com/hakulab/oxide-code/pull/1783))
  - Capture `project_root`, `is_subagent`, and `agent_profile` attribution in `stats.db` schema v2 and expose `is_subagent` and `agent_profile` on `HookInput` and `ox-plugin-guard` templates ([#1985](https://github.com/hakulab/oxide-code/pull/1985), [#2008](https://github.com/hakulab/oxide-code/pull/2008))

#### Core, Sessions, and Protocol

- _(core,tools,tui)_ Support detaching running foreground `bash` commands and subagents to the background with `Ctrl+B Ctrl+B` (`detach-task`), auto-promote foreground `bash` commands without an explicit `timeout_secs` after 120 s, and guard exit when background tasks are still running while recording cancelled tasks in the parent session ([#1853](https://github.com/hakulab/oxide-code/pull/1853))

- _(session,tui)_ Capture pre-edit file snapshots (`0600` staged blobs in `sessions.db` schema v2) with symlink-safe validation and abandoned-turn cleanup, and integrate coalesced file restoration with external drift detection and conflict prompts into `/rewind` ([#1787](https://github.com/hakulab/oxide-code/pull/1787), [#2000](https://github.com/hakulab/oxide-code/pull/2000), [#2005](https://github.com/hakulab/oxide-code/pull/2005))

- _(cli,session,tui)_ Expand CLI session resumption, cost tracking, and structured message display:

  - Add `-c` / `--continue` and `-r` / `--resume` CLI flags and auto-title interactive sessions from the first user prompt ([#1844](https://github.com/hakulab/oxide-code/pull/1844), [#1845](https://github.com/hakulab/oxide-code/pull/1845))
  - Persist cumulative root and subagent session costs in SQLite across resumes and compaction ([#1966](https://github.com/hakulab/oxide-code/pull/1966), [#2007](https://github.com/hakulab/oxide-code/pull/2007))
  - Store structured `MessageDisplay` metadata to preserve raw `$skill` prompts and render subagent results as Markdown ([#1893](https://github.com/hakulab/oxide-code/pull/1893), [#1936](https://github.com/hakulab/oxide-code/pull/1936), [#1956](https://github.com/hakulab/oxide-code/pull/1956))

- _(core,subagent)_ Add universal tool output capping and subagent workflow improvements:

  - Cap oversized tool outputs exceeding 68 KiB or 2,500 lines in `ox-core` with private spill-to-disk under `$XDG_STATE_HOME/ox/tool-outputs/` and UTF-8-safe head / tail previews ([#1963](https://github.com/hakulab/oxide-code/pull/1963))
  - Surface live subagent progress in `invoke_subagent` rows, expose deferred tools to fresh subagents, preserve teammate context across wake-ups, and attach redacted provider fallback diagnostics on subagent and `host/complete` errors ([#1839](https://github.com/hakulab/oxide-code/pull/1839), [#1891](https://github.com/hakulab/oxide-code/pull/1891), [#1933](https://github.com/hakulab/oxide-code/pull/1933), [#1935](https://github.com/hakulab/oxide-code/pull/1935))

- _(protocol)_ Complete `ox-protocol` v1 wire schema coverage with concrete `WireMessage` / `WireContentBlock` payloads stripping inline compaction attachment bytes to metadata-only `omitted` placeholders, session-scoped task RPC parameters, `stats/summary` windowed usage queries, a canonical wire color grammar supporting 256-color indices and `"reset"`, `ToolDisplay` block / field caps, and forward-compatible enum / array deserialization ([#2004](https://github.com/hakulab/oxide-code/pull/2004), [#2014](https://github.com/hakulab/oxide-code/pull/2014))

#### Extensions, MCP, and ACP

- _(mcp)_ Expand remote MCP authentication, scoping, and reconnection in `ox-plugin-mcp`:

  - Add OAuth 2.1 + PKCE covering RFC 9728 / 8414 / OIDC / RFC 7591 discovery with loopback SSRF protection and RFC 8414 `issuer` validation, loopback callback, a file-locked `0600` token store, non-blocking `auth_required` startup, and `/mcp auth` / `ox mcp auth` ([#1859](https://github.com/hakulab/oxide-code/pull/1859), [#2008](https://github.com/hakulab/oxide-code/pull/2008))
  - Add `auth_command` TTL caching with proactive and single-flight HTTP `401` refresh, `subagent_only` tool scoping, configurable `max_list_pages` pagination caps, bounded HTTP reconnection, and live `/mcp reconnect [server]` ([#1784](https://github.com/hakulab/oxide-code/pull/1784), [#1859](https://github.com/hakulab/oxide-code/pull/1859))

- _(acp)_ Expand client capability proxying, session MCP servers, and background subagents in `ox acp`:

  - Add client-first capability proxying configurable via `[acp].proxy_client_capabilities` for `fs/*` with `readTextFile` + `writeTextFile` write verification, `terminal/*` with host-scoped task IDs, and `elicitation/create` backed by `ask_user` ([#1860](https://github.com/hakulab/oxide-code/pull/1860), [#2007](https://github.com/hakulab/oxide-code/pull/2007))
  - Add validated session-scoped `stdio` / `http` `mcpServers` and per-session background subagents and persistent teammates with `team_update` streaming ([#1785](https://github.com/hakulab/oxide-code/pull/1785), [#1860](https://github.com/hakulab/oxide-code/pull/1860))

- _(skills)_ Add a GitHub MCP fallback to the bundled `/feedback` skill for duplicate-issue search and issue submission when `gh` is unavailable or unauthenticated ([#1981](https://github.com/hakulab/oxide-code/pull/1981))

### Changed

#### Core, Compaction, and Guard

- _(core,protocol,compaction)_ Upgrade compaction storage and cancellation contracts:

  - Store compaction metadata structurally in `sessions.db` schema v2 with automatic migration, read-only legacy v1 compatibility, atomic single-transaction compaction persistence, stale commit rejection, and structured modified / read file lists ([#1854](https://github.com/hakulab/oxide-code/pull/1854), [#2005](https://github.com/hakulab/oxide-code/pull/2005))
  - Add bidirectional `$/cancelRequest` forwarding and workspace trust gating for relative `prompt_file` paths in `ox-plugin-compaction` ([#2008](https://github.com/hakulab/oxide-code/pull/2008))

- _(core,guard)_ Tighten project-overlay guard boundaries and subagent dispatch:

  - Make global `[auto_classifier]` authoritative over project overlays and confine Layer 2 `.ox/guard.toml` overlays so they cannot unlock `Auto` mode, return `Allow` verdicts, or widen `[file_edits].allow_paths` outside the workspace ([#1963](https://github.com/hakulab/oxide-code/pull/1963), [#2001](https://github.com/hakulab/oxide-code/pull/2001))
  - Require explicit `background` in `invoke_subagent` when a team exists ([#1963](https://github.com/hakulab/oxide-code/pull/1963))

#### Interactive TUI and Sessions

- _(tui)_ Overhaul overlay, footer, and navigation ergonomics:

  - Move overlays and scrollable completion popups into a floating pass above a stationary system status row, align status chrome on a shared column-2 left rail with flush-left statuslines, and unify fullscreen chrome, scroll counters, and severity-styled notices ([#1811](https://github.com/hakulab/oxide-code/pull/1811), [#1817](https://github.com/hakulab/oxide-code/pull/1817), [#1819](https://github.com/hakulab/oxide-code/pull/1819), [#1830](https://github.com/hakulab/oxide-code/pull/1830), [#1838](https://github.com/hakulab/oxide-code/pull/1838), [#1842](https://github.com/hakulab/oxide-code/pull/1842), [#1850](https://github.com/hakulab/oxide-code/pull/1850), [#1965](https://github.com/hakulab/oxide-code/pull/1965), [#1982](https://github.com/hakulab/oxide-code/pull/1982), [#1983](https://github.com/hakulab/oxide-code/pull/1983), [#1995](https://github.com/hakulab/oxide-code/pull/1995), [#1996](https://github.com/hakulab/oxide-code/pull/1996))
  - Unify exit safety guards and non-filterable confirmation dialogs, prefill required-argument commands from the Command Palette, slim `/mode` while moving hook and guard inventories to `/doctor`, prioritize active tasks in the task strip, resolve keybinding hints dynamically, and retire built-in contextual tips once used ([#1885](https://github.com/hakulab/oxide-code/pull/1885), [#1887](https://github.com/hakulab/oxide-code/pull/1887), [#1888](https://github.com/hakulab/oxide-code/pull/1888), [#1890](https://github.com/hakulab/oxide-code/pull/1890), [#1895](https://github.com/hakulab/oxide-code/pull/1895), [#1934](https://github.com/hakulab/oxide-code/pull/1934), [#1986](https://github.com/hakulab/oxide-code/pull/1986), [#2010](https://github.com/hakulab/oxide-code/pull/2010))

- _(session,tui)_ Propagate archive state to descendant sessions across SQLite queries and retention pruning while blocking archival of active ancestors and unarchiving of descendants with archived ancestors, and render right-aligned filter chips in `/resume` ([#1987](https://github.com/hakulab/oxide-code/pull/1987))

#### Documentation and Website

- _(docs,website)_ Document architectural design principles in `docs/architecture/principles.md`, cross-link canonical reference pages, align docs and migration skills with shipped behavior, and add the brand icon to the Starlight documentation header ([#1855](https://github.com/hakulab/oxide-code/pull/1855), [#1857](https://github.com/hakulab/oxide-code/pull/1857), [#1957](https://github.com/hakulab/oxide-code/pull/1957), [#1999](https://github.com/hakulab/oxide-code/pull/1999))

### Fixed

#### Core, Providers, and Sessions

- _(core,tui)_ Stabilize session prompt caches across turns and compaction by reusing session-start context, preserving first-use activated tool schema order, and sending session-specific OpenAI cache keys while isolating ephemeral subagent telemetry ([#1938](https://github.com/hakulab/oxide-code/pull/1938))

- _(core)_ Harden agent execution and provider streaming:

  - Synthesize cancelled tool results on cancel or stream drop to preserve tool-call replay invariants, re-check Plan mode after async permission awaits, reject disallowed attachment converter output blocks, and prevent concurrent-write conflicts on forked subagent prefixes ([#1956](https://github.com/hakulab/oxide-code/pull/1956), [#2005](https://github.com/hakulab/oxide-code/pull/2005))
  - Parse typeless OpenAI Responses SSE error frames, buffer split Anthropic `signature_delta` chunks, and handle standalone Gemini `thought_signature` parts ([#1963](https://github.com/hakulab/oxide-code/pull/1963), [#2005](https://github.com/hakulab/oxide-code/pull/2005))

- _(core)_ Default dual-matcher skills declaring both `on-files` and `on-tools` to intersection (`on-match: all`, with `on-match: any` opt-in), ignore directory paths during `on-files` matching, and deduplicate auto-loaded and pinned skills across turns ([#1810](https://github.com/hakulab/oxide-code/pull/1810), [#1836](https://github.com/hakulab/oxide-code/pull/1836), [#1847](https://github.com/hakulab/oxide-code/pull/1847))

- _(session,tui)_ Defer persisting new interactive sessions to SQLite until the first turn completes, and isolate async `!cmd` / `!!cmd` shell completions across session transitions while persisting idle injected shell turns and preserving rewind alignment ([#1843](https://github.com/hakulab/oxide-code/pull/1843), [#2006](https://github.com/hakulab/oxide-code/pull/2006))

#### Interactive TUI and Stats

- _(protocol,core,stats)_ Unify `/context` and `/stats` Context tab reconciliation via `SessionContextSnapshot::reconcile()` and track priced-turn cost coverage across TUI, Markdown, and HTML outputs with `~` partial-pricing indicators ([#1827](https://github.com/hakulab/oxide-code/pull/1827), [#1848](https://github.com/hakulab/oxide-code/pull/1848), [#1964](https://github.com/hakulab/oxide-code/pull/1964))

- _(tui)_ Fix transcript rendering, input handling, and sanitization:

  - Add progressive disclosure and viewport caching for large transcript entries, `[+]` click toggling for individual entries, composer cursor visibility and `Esc` tip-banner dismissal while busy, and container-inline fenced code blocks in incremental Markdown rendering ([#1807](https://github.com/hakulab/oxide-code/pull/1807), [#1808](https://github.com/hakulab/oxide-code/pull/1808), [#1812](https://github.com/hakulab/oxide-code/pull/1812), [#1841](https://github.com/hakulab/oxide-code/pull/1841), [#2010](https://github.com/hakulab/oxide-code/pull/2010))
  - Fix bare URL autolinking at CJK boundaries, WSL UTF-8 clipboard reads and writes, `/resume` canonical and raw cwd matching, `/side` error preservation, `ExactAndPrefix` keybinding chord expiry, orphaned running tool rows on turn end, and terminal escape sanitization across `/diff` stderr and Focus summaries ([#1883](https://github.com/hakulab/oxide-code/pull/1883), [#1957](https://github.com/hakulab/oxide-code/pull/1957), [#2006](https://github.com/hakulab/oxide-code/pull/2006), [#2010](https://github.com/hakulab/oxide-code/pull/2010))

#### Plugins and OS Primitives

- _(plugins,sys)_ Harden official plugins and OS file primitives:

  - Isolate background tasks per `session_id` in `ox-plugin-tools`, allow read-only `kind = "agent"` guard rules to run without prompting, and guard `ox-plugin-mcp` tool resolution during shutdown and reconnection ([#1956](https://github.com/hakulab/oxide-code/pull/1956), [#2001](https://github.com/hakulab/oxide-code/pull/2001), [#2008](https://github.com/hakulab/oxide-code/pull/2008))
  - Harden `ox-plugin-guard` verdict parsing and redaction, sanitize C1 control sequences in `ox-plugin-statusline`, include target paths in `grep` I/O errors, and harden private regular-file opens against symlinks and readerless FIFOs ([#1809](https://github.com/hakulab/oxide-code/pull/1809), [#1813](https://github.com/hakulab/oxide-code/pull/1813), [#1835](https://github.com/hakulab/oxide-code/pull/1835), [#2000](https://github.com/hakulab/oxide-code/pull/2000))

[0.3.0]: https://github.com/hakulab/oxide-code/compare/v0.2.0...v0.3.0

## [0.3.0-alpha.3] - 2026-12-25

### Highlights

- Interactive TUI navigation and layout expand with a searchable `/help` overlay, Focus transcript view (`Ctrl+Shift+O` / `Alt+O`) that collapses completed tool calls and thinking blocks into clickable summary rows, floating overlays above a stationary system status row, shell composer mode styling for `!` and `!!` prefixes, expandable running tool calls, a floating jump-to-bottom pill, and a unified exit safety guard.
- Statusline and session ergonomics improve with linked Git worktree indicators and main-repo directory names, semantic Git diff counts, a composite `model + effort` pill with independent click targets, clickable statusline shortcuts, Normal-view keybinding hints, persistent SQLite session cost tracking across resumes and subagents, and inherited session archive state.
- Core reliability and telemetry harden with universal tool output capping and private spill-to-disk in `ox-core`, OpenAI Responses SSE error handling for typeless frames, `<user_intent>` context and declarative `[auto_classifier]` policy lists in `ox-plugin-guard`, and `project_root`, `is_subagent`, and `agent_profile` attribution in `ox-plugin-stats`.

### Added

- _(tui)_ Add a searchable `/help [query]` overlay covering built-in commands, plugin commands, skills with activation metadata, and keybindings with tiered matching and direct action dispatch, and make the startup welcome screen interactive across wide and compact layouts ([#1995](https://github.com/hakulab/oxide-code/pull/1995))
- _(tui,statusline)_ Add Focus transcript view (`[tui].transcript_view`, toggled via `Ctrl+Shift+O` or `Alt+O`) to collapse contiguous completed tool calls and thinking blocks into clickable summary rows while keeping running and failed tools visible, paired with `FOCUS` / `EXPANDED` statusline badges and configurable Normal-view shortcut hints (`[statusline.expanded] show_hint = true`) ([#1966](https://github.com/hakulab/oxide-code/pull/1966), [#1996](https://github.com/hakulab/oxide-code/pull/1996))
- _(tui)_ Add shell command mode composer styling for `!` and `!!` prefixes with `SHELL` and `SHELL · LOCAL` border badges, expandable arguments on running tool calls, a clickable floating jump-to-bottom pill with unread tracking in the main transcript and Side Chat, `Ctrl+Enter` promotion of queued user steering messages to interrupt mode, and clickable session mode badges across bordered and borderless layouts ([#1982](https://github.com/hakulab/oxide-code/pull/1982), [#1986](https://github.com/hakulab/oxide-code/pull/1986), [#1996](https://github.com/hakulab/oxide-code/pull/1996))
- _(statusline,tui)_ Add Git diff counts (`[statusline.git].show_counts`), linked worktree clarity with main repository names in `dir` and worktree badges enabled by default, a composite `model + effort` pill with independent click regions, and unified clickable statusline command dispatch for `/context`, `/stats`, `/model`, `/effort`, `/resume`, and `/diff` ([#1966](https://github.com/hakulab/oxide-code/pull/1966), [#1989](https://github.com/hakulab/oxide-code/pull/1989))
- _(core,session)_ Persist cumulative root and cross-model subagent session costs in SQLite `sessions.db` and restore them across interactive `/resume` and CLI `--resume` / `-c` sessions, preserving totals across compaction ([#1966](https://github.com/hakulab/oxide-code/pull/1966))
- _(protocol,core,stats)_ Capture `project_root`, `is_subagent`, and `agent_profile` attribution on `usage_events` in `ox-plugin-stats` with an idempotent in-place `stats.db` column upgrade, and expose `is_subagent` and `agent_profile` on `HookInput` and `ox-plugin-guard` templates ([#1985](https://github.com/hakulab/oxide-code/pull/1985))
- _(core,guard)_ Cap oversized tool outputs exceeding 68 KiB or 2,500 lines in `ox-core` with private spill-to-disk under `$XDG_STATE_HOME/ox/tool-outputs/` and UTF-8-safe head / tail previews, forward the latest user-authored turn as `prompt` on `PermissionRequest` hooks, and render `<user_intent>` alongside declarative `environment`, `allow`, and `soft_deny` lists with `"$defaults"` expansion in `[auto_classifier]` ([#1963](https://github.com/hakulab/oxide-code/pull/1963))
- _(skills)_ Add a GitHub MCP fallback to the bundled `/feedback` skill for duplicate-issue search and issue submission when `gh` is unavailable or unauthenticated ([#1981](https://github.com/hakulab/oxide-code/pull/1981))

### Changed

- _(tui)_ Move overlays and completion popups into a floating pass above a stationary system status row with a breathing gap above it in normal density, align status chrome and tool icons on a shared column-2 left rail while keeping the statusline flush-left at column 0, and unify list overlay chrome, scrollable completion popups, `Esc` / `q` dismissal policies, non-filterable `/mode`, and scrollable info overlay rendering for `/peers` and Markdown plugin output ([#1965](https://github.com/hakulab/oxide-code/pull/1965), [#1982](https://github.com/hakulab/oxide-code/pull/1982), [#1983](https://github.com/hakulab/oxide-code/pull/1983), [#1995](https://github.com/hakulab/oxide-code/pull/1995), [#1996](https://github.com/hakulab/oxide-code/pull/1996))
- _(tui,protocol)_ Unify exit safety guards across `/quit` and `Ctrl+C` / `Ctrl+D` notices, center wide welcome layouts with clean model display names across welcome, `/context`, and `/stats`, and restyle danger notices with bold error styling and a warning glyph without reversed video ([#1982](https://github.com/hakulab/oxide-code/pull/1982), [#1986](https://github.com/hakulab/oxide-code/pull/1986), [#1995](https://github.com/hakulab/oxide-code/pull/1995))
- _(session,tui)_ Propagate archive state to descendant sessions across SQLite queries and retention pruning while blocking archival of active ancestors and unarchiving of descendants with archived ancestors, page root sessions in the welcome recent list, and render right-aligned soft filter chips with grapheme-safe input slicing in `/resume` ([#1987](https://github.com/hakulab/oxide-code/pull/1987))
- _(core,guard)_ Make global `[auto_classifier]` configuration strictly authoritative over project overlays and require explicit `background` in `invoke_subagent` when a team exists ([#1963](https://github.com/hakulab/oxide-code/pull/1963))

### Fixed

- _(core)_ Parse typeless OpenAI Responses SSE error envelopes and ignore unknown typeless metadata frames without masking premature EOF ([#1963](https://github.com/hakulab/oxide-code/pull/1963))
- _(stats)_ Track priced-turn cost coverage across TUI, Markdown, and HTML outputs so mixed `$0` and unpriced turns fall back cleanly and partial pricing displays `~` with coverage details, align the wide Overview divider and full-width Highlights table, switch bar fill glyphs from `█` to `▆`, and format singular counts as `1 turn` ([#1964](https://github.com/hakulab/oxide-code/pull/1964))

[0.3.0-alpha.3]: https://github.com/hakulab/oxide-code/compare/v0.3.0-alpha.2...v0.3.0-alpha.3

## [0.3.0-alpha.2] - 2026-12-25

### Highlights

- An opt-in local session host daemon (`ox daemon`, disabled by default) hosts multi-client ACP and headless sessions over a peer-verified Unix socket with `ox attach`, `ox run --daemon`, `ox acp --daemon`, event replay, observer isolation, and automatic workspace lifecycle cleanup.
- Permission evaluation splits into two stages (`Policy` before the session cache and `Classifier` after it) so deterministic `ask` rules remain enforced while cached decisions short-circuit LLM classifiers, `Auto` mode can evaluate unsandboxed `bash` calls against their stated `reason`, and `ox-plugin-guard` gains concurrent `hook/invoke` dispatch with host-side deadlines and per-rule circuit breaking.
- The interactive TUI adds an ephemeral startup welcome screen with clickable recent sessions, configurable multi-row statuslines with built-in `dir`, `git`, `cost`, and `mode` segments (keeping a single-row default), Markdown rendering for subagent results, raw `$skill` prompt display, a configurable `clear-input` command (`Alt+U`), and smarter contextual tips that retire once used.
- Sandbox ergonomics improve with `$XDG_*_HOME` path expansion, home-redacted denial hints on foreground and background `bash` failures, and bundled `bubblewrap` in the Linux Nix runtime wrapper, alongside prompt-cache stability fixes, WSL UTF-8 clipboard support, and CJK-safe bare URL autolinking.

### Added

- _(daemon,acp)_ Add an opt-in unified session host daemon (`ox daemon start|stop|status|restart`, `ox attach <session-id> [--observer]`, `ox run --daemon`, `ox acp --daemon`, and `[daemon]` config) with peer-UID-verified Unix sockets, multi-client event replay, per-session callback and mailbox isolation, observer mutation guards, and global `--config` support ([#1881](https://github.com/hakulab/oxide-code/pull/1881), [#1958](https://github.com/hakulab/oxide-code/pull/1958))
- _(permissions,guard)_ Split `PermissionRequest` evaluation into `Policy` and `Classifier` stages around the session permission cache, let `Auto`-mode classifiers evaluate unsandboxed `bash` (`sandbox: false`) calls against `reason`, add host-side `host/complete` `timeout_ms` deadlines and bidirectional cancellation, and upgrade `ox-plugin-guard` with concurrent `hook/invoke` dispatch and per-rule, per-session circuit breaking with redacted diagnostics ([#1892](https://github.com/hakulab/oxide-code/pull/1892), [#1959](https://github.com/hakulab/oxide-code/pull/1959))
- _(permissions)_ Honor configured and CLI initial session modes (gating `Auto` on an active classifier) and reload plugin and command-hook configuration without altering active session sandbox or attachment policies ([#1937](https://github.com/hakulab/oxide-code/pull/1937))
- _(tui)_ Add an ephemeral high-density startup welcome screen (`[tui] show_welcome = true`) displaying version, active model, sandbox status, plugin and skill readiness, clickable recent directory sessions, and dynamic shortcut entry points ([#1904](https://github.com/hakulab/oxide-code/pull/1904))
- _(statusline)_ Add built-in `dir`, `git` (with non-blocking stale-while-revalidate caching and green clean-repo styling), `cost`, and `mode` (with `YOLO` highlighting and narrow-terminal priority boost) segments, configurable multi-row layouts via `[[statusline.rows]]` with optional per-row `style` overrides (keeping a single-row default), transparent `plain` backgrounds, and semantic `powerline` segment colors ([#1889](https://github.com/hakulab/oxide-code/pull/1889), [#1896](https://github.com/hakulab/oxide-code/pull/1896), [#1903](https://github.com/hakulab/oxide-code/pull/1903))
- _(core,tui)_ Track structured `MessageDisplay` metadata in SQLite `sessions.db` with forward-compatible deserialization and orphan-blob GC to preserve raw `$skill` prompts and user-only steering recall, unify background task notifications with status, model, and elapsed time, route plugin results to the initiating peer, and render subagent results as Markdown while keeping full transcripts accessible ([#1893](https://github.com/hakulab/oxide-code/pull/1893), [#1936](https://github.com/hakulab/oxide-code/pull/1936), [#1956](https://github.com/hakulab/oxide-code/pull/1956))
- _(sandbox)_ Expand `$XDG_DATA_HOME`, `$XDG_STATE_HOME`, `$XDG_CACHE_HOME`, and `$XDG_CONFIG_HOME` prefixes in `[sandbox]` path lists and append home-redacted denial diagnostics on foreground and background sandboxed `bash` failures, preserving streaming denial detection across foreground-to-background adoption ([#1894](https://github.com/hakulab/oxide-code/pull/1894), [#1935](https://github.com/hakulab/oxide-code/pull/1935), [#1956](https://github.com/hakulab/oxide-code/pull/1956))
- _(subagent)_ Expose available deferred tools to fresh subagents, surface fork restriction notices, preserve teammate context across wake-ups, and attach redacted raw-model provider fallback diagnostics in subagent errors and `host/complete` ([#1891](https://github.com/hakulab/oxide-code/pull/1891), [#1933](https://github.com/hakulab/oxide-code/pull/1933), [#1935](https://github.com/hakulab/oxide-code/pull/1935))
- _(tui)_ Add a configurable `clear-input` command (`Alt+U` by default) for the main composer and Side Chat with undo preservation, paired with a contextual tip when partial line kills leave text in a multiline draft ([#1882](https://github.com/hakulab/oxide-code/pull/1882), [#1897](https://github.com/hakulab/oxide-code/pull/1897))

### Changed

- _(tui,doctor)_ Slim `/mode` to focus on mode selection and live Auto-mode classifier status while moving structured hook and guard-rule inventories to `ox doctor` / `/doctor`, and unify session mode badges across all modes without duplicating the badge in the header when the composer border is visible ([#1890](https://github.com/hakulab/oxide-code/pull/1890), [#1895](https://github.com/hakulab/oxide-code/pull/1895))
- _(tui)_ Prioritize running and waiting background tasks ahead of a collapsible finished-tasks summary row in the background task strip ([#1887](https://github.com/hakulab/oxide-code/pull/1887))
- _(tui)_ Prefer contextual tips when general hints also qualify, cap non-contextual hints to one display, and retire built-in tips automatically once the user demonstrates the feature ([#1885](https://github.com/hakulab/oxide-code/pull/1885))
- _(tui)_ Format minute-scale activity durations compactly (`1m`, `2m05s`, `1h01m`) with a keybinding-aware detach hint and `Esc` confirmation cancel, show Side Chat activity above its composer, lead scroll hints with arrow keys, sort completion items case-insensitively, and allow clicking session recap cards to toggle collapse ([#1888](https://github.com/hakulab/oxide-code/pull/1888), [#1934](https://github.com/hakulab/oxide-code/pull/1934))

### Fixed

- _(core,tui)_ Stabilize session prompt caches across turns and compaction by reusing session-start context, preserving first-use activated tool schema order, and sending session-specific OpenAI cache keys while isolating ephemeral subagent telemetry ([#1938](https://github.com/hakulab/oxide-code/pull/1938))
- _(core,mcp)_ Prevent concurrent-write conflicts on forked subagent prefixes, project concise provider HTTP error messages, and guard `ox-plugin-mcp` tool resolution during bridge shutdown and reconnection ([#1956](https://github.com/hakulab/oxide-code/pull/1956))
- _(tui,docs)_ Stop bare URL autolinking at CJK prose and punctuation while preserving balanced inner delimiters, finalize orphaned running tool rows and pending permission prompts on turn completion or error, keep task preview state synchronized across evictions, sanitize welcome and Markdown export labels, and align reference docs and migration skills with shipped behavior ([#1957](https://github.com/hakulab/oxide-code/pull/1957))
- _(tui)_ Preserve UTF-8 text verbatim through WSL clipboard reads and writes via PowerShell fallback with bounded timeouts and serialized background writes ([#1883](https://github.com/hakulab/oxide-code/pull/1883))
- _(nix)_ Bundle `bubblewrap` in the Linux `ox` runtime wrapper (`--suffix PATH`) so Nix installations can use the `bwrap` sandbox backend without a host-wide `bubblewrap` package ([#1932](https://github.com/hakulab/oxide-code/pull/1932))

[0.3.0-alpha.2]: https://github.com/hakulab/oxide-code/compare/v0.3.0-alpha.1...v0.3.0-alpha.2

## [0.3.0-alpha.1] - 2026-12-23

### Highlights

- OS-level sandboxing (`[sandbox]`, enabled by default) enforces workspace write containment and sensitive-path read protection across `bash` and file tools using macOS Seatbelt and Linux `bwrap` / Landlock / seccomp backends, with `ox doctor` diagnostics and unsandboxed `bash` permission escalation.
- Remote MCP support adds OAuth 2.1 with PKCE, RFC 9728 / 8414 / 7591 discovery, non-blocking `auth_required` startup with `/mcp auth` and `ox mcp auth`, `auth_command` TTL caching with single-flight HTTP `401` refresh, `subagent_only` tool scoping, bounded HTTP reconnection, and live `/mcp reconnect`.
- Native ACP (`ox acp`) gains client-first capability proxying (`fs/*`, `terminal/*`, and `elicitation/create` via `ask_user`), session-scoped `mcpServers`, and per-session background subagents with `team_update` event streaming.
- Interactive TUI workflows expand with drag-to-select copy under mouse capture, persistent per-project prompt history (`Ctrl+R` and `/history`), unified large-paste text attachments and inline cursor-positioned attachment chips, cooperative `Ctrl+B Ctrl+B` foreground-to-background task detaching (with 120 s `bash` auto-promotion), pre-edit file snapshots integrated into `/rewind`, `-c` / `-r` CLI session resume flags, and `/stats report` HTML analytics.
- SQLite `sessions.db` schema v2 stores compaction metadata structurally with automatic migration and one-way XML rendering, `/context` and `/stats` share one provider-reconciled breakdown calculation, and `docs/architecture/principles.md` documents the project's core architectural principles with cross-linked reference pages.

### Breaking changes

- _(cli)_ Make `--config` long-only (`--config` / `OX_CONFIG`) across the CLI and reassign `-c` to `--continue`, requiring callers passing `-c <path>` to migrate to `--config <path>` or `OX_CONFIG` ([#1845](https://github.com/hakulab/oxide-code/pull/1845))

### Added

- _(sandbox)_ Add OS-level sandboxing (`[sandbox]`, enabled by default) with macOS Seatbelt and Linux `bwrap` / Landlock / seccomp backends (`linux_backend = "auto" | "landlock" | "bwrap"`), an `ox --sandbox-exec` trampoline, `ox doctor` backend diagnostics, workspace write containment with verified Git worktree handling, file and search tool boundary enforcement, and permission escalation plus separate session-cache keys for `bash` calls requesting `sandbox: false` with a required `reason` ([#1786](https://github.com/hakulab/oxide-code/pull/1786), [#1852](https://github.com/hakulab/oxide-code/pull/1852), [#1858](https://github.com/hakulab/oxide-code/pull/1858))
- _(mcp)_ Add OAuth 2.1 + PKCE in `ox-plugin-mcp` (RFC 9728 / 8414 / OIDC / RFC 7591 discovery, loopback callback, file-locked `0600` token store, non-blocking `auth_required` startup, and `/mcp auth` / `ox mcp auth`), `auth_command` TTL caching with proactive and single-flight HTTP `401` refresh, and `subagent_only` tool scoping ([#1859](https://github.com/hakulab/oxide-code/pull/1859))
- _(mcp)_ Add configurable pagination caps (`max_list_pages`) with `nextCursor` cycle detection, bounded exponential-backoff HTTP reconnection with actionable TLS / proxy / auth hints, automatic mid-session Streamable HTTP drop recovery, and live `/mcp reconnect [server]` manifest refresh ([#1784](https://github.com/hakulab/oxide-code/pull/1784))
- _(acp)_ Add client-first capability proxying (`fs/*`, `terminal/*`, and `elicitation/create` backed by `ask_user`, configurable via `[acp].proxy_client_capabilities`) and validated session-scoped `stdio` / `http` `mcpServers` with live tool layering and clean session-close teardown ([#1860](https://github.com/hakulab/oxide-code/pull/1860))
- _(acp)_ Support per-session background subagents and persistent teammates in `ox acp` with session-scoped subagent permissions, peer mail delivery across turns, `team_update` streaming (with `[team]` thought-chunk fallback), and deadlock-free teardown ([#1785](https://github.com/hakulab/oxide-code/pull/1785))
- _(core,tools,tui)_ Support detaching running foreground `bash` commands and subagents to the background with `Ctrl+B Ctrl+B` (`detach-task`), auto-promote foreground `bash` commands without an explicit `timeout_secs` after 120 s, and guard exit when background tasks are still running while recording cancelled tasks in the parent session ([#1853](https://github.com/hakulab/oxide-code/pull/1853))
- _(session,tui)_ Capture pre-edit file snapshots (`0600` staged blobs stored in `sessions.db` schema v2) and integrate coalesced file restoration with external drift detection and conflict prompts into `/rewind` ([#1787](https://github.com/hakulab/oxide-code/pull/1787))
- _(tui,core,acp)_ Persist per-project prompt history in `$XDG_STATE_HOME/ox/history.jsonl` (`0600`) with multiline `Ctrl+R` reverse search (`Tab` to toggle all projects) and `/history [clear [--all]]`, unify large pastes into `text/plain` `ContentBlock::Attachment` chips with preset-aware attachment icons and uncataloged model text decoding, and insert attachments inline at the cursor position ([#1840](https://github.com/hakulab/oxide-code/pull/1840), [#1851](https://github.com/hakulab/oxide-code/pull/1851))
- _(tui)_ Support screen-buffer drag-to-select copy across TUI panes while mouse capture is enabled (with wide CJK / emoji boundary snapping, auto-follow pause during streaming, and best-effort local OS clipboard fallback alongside OSC 52), plus a runtime `/mouse` capture toggle ([#1820](https://github.com/hakulab/oxide-code/pull/1820), [#1849](https://github.com/hakulab/oxide-code/pull/1849))
- _(cli,session,tui)_ Add `-c` / `--continue` and `-r` / `--resume` CLI session flags and auto-title interactive sessions from the first user prompt ([#1844](https://github.com/hakulab/oxide-code/pull/1844), [#1845](https://github.com/hakulab/oxide-code/pull/1845))
- _(stats)_ Add `/stats report [24h|7d|30d|all] [--open]` to generate self-contained, zero-CDN HTML analytics reports with Catppuccin Latte / Mocha themes, inline SVG charts, a keyboard-navigable 24-week heatmap, and sortable tables ([#1783](https://github.com/hakulab/oxide-code/pull/1783))
- _(core,acp,tui)_ Surface live subagent progress in `invoke_subagent` rows and open the `/context` breakdown overlay on statusline context click ([#1814](https://github.com/hakulab/oxide-code/pull/1814), [#1839](https://github.com/hakulab/oxide-code/pull/1839))
- _(tui)_ Guard the permission modal against accidental keystrokes while typing and allow inline `$` and `@` completion triggers after CJK characters and punctuation ([#1816](https://github.com/hakulab/oxide-code/pull/1816), [#1818](https://github.com/hakulab/oxide-code/pull/1818), [#1837](https://github.com/hakulab/oxide-code/pull/1837))

### Changed

- _(core,protocol,compaction)_ Store compaction metadata structurally in `sessions.db` schema v2 with automatic migration from v1 and early v2 databases, add structured modified / read file lists to compaction RPCs, and render `<compaction-summary>` envelopes one-way while preserving `<active-skills>` across resume and fork ([#1854](https://github.com/hakulab/oxide-code/pull/1854))
- _(tui)_ Unify fullscreen chrome, disclosure chevrons, ASCII-safe navigation hints, `{first}-{last}/{total}` scroll counters, and severity-styled local notices, prioritize identifier keys in width-fitted tool summaries, align collapsed thinking gutters with inline Markdown rendering, and refine tip banner, inline overlay, and live activity indicator spacing ([#1811](https://github.com/hakulab/oxide-code/pull/1811), [#1817](https://github.com/hakulab/oxide-code/pull/1817), [#1819](https://github.com/hakulab/oxide-code/pull/1819), [#1830](https://github.com/hakulab/oxide-code/pull/1830), [#1838](https://github.com/hakulab/oxide-code/pull/1838), [#1842](https://github.com/hakulab/oxide-code/pull/1842), [#1850](https://github.com/hakulab/oxide-code/pull/1850))
- _(docs,website)_ Document architectural design principles in `docs/architecture/principles.md`, cross-link canonical reference pages across `docs/`, and add the brand icon to the Starlight documentation header ([#1855](https://github.com/hakulab/oxide-code/pull/1855), [#1857](https://github.com/hakulab/oxide-code/pull/1857))

### Fixed

- _(protocol,core,stats)_ Unify `/context` and `/stats` Context tab reconciliation via `SessionContextSnapshot::reconcile()` and clarify share headers, `Estimate reconciliation`, `Free space` window overages, and `Session prompt cache` labels ([#1827](https://github.com/hakulab/oxide-code/pull/1827), [#1848](https://github.com/hakulab/oxide-code/pull/1848))
- _(core)_ Default dual-matcher skills declaring both `on-files` and `on-tools` to intersection (`on-match: all`, with `on-match: any` opt-in), ignore directory paths during `on-files` matching, and deduplicate auto-loaded and pinned skills across session turns ([#1810](https://github.com/hakulab/oxide-code/pull/1810), [#1836](https://github.com/hakulab/oxide-code/pull/1836), [#1847](https://github.com/hakulab/oxide-code/pull/1847))
- _(session,tui)_ Defer persisting new interactive sessions to SQLite until the first turn completes ([#1843](https://github.com/hakulab/oxide-code/pull/1843))
- _(tui)_ Add progressive disclosure and viewport render caching for large transcript entries, toggle individual entries on `[+]` click, keep the composer cursor visible while the agent is running, and allow `Esc` to dismiss the active tip banner while busy ([#1807](https://github.com/hakulab/oxide-code/pull/1807), [#1808](https://github.com/hakulab/oxide-code/pull/1808), [#1812](https://github.com/hakulab/oxide-code/pull/1812), [#1841](https://github.com/hakulab/oxide-code/pull/1841))
- _(plugins)_ Improve `ox-plugin-guard` auto-classifier verdict parsing, diagnostics, and redaction, sanitize C1 control sequences in `ox-plugin-statusline`, and include the target path in `grep` I/O errors and failed summaries ([#1809](https://github.com/hakulab/oxide-code/pull/1809), [#1813](https://github.com/hakulab/oxide-code/pull/1813), [#1835](https://github.com/hakulab/oxide-code/pull/1835))

[0.3.0-alpha.1]: https://github.com/hakulab/oxide-code/compare/v0.2.0...v0.3.0-alpha.1

## [0.2.0] - 2026-12-21

### Highlights

- Clean-slate v0.2 architecture built on a minimal, TUI-free Rust core (`ox-core`) with native streaming clients for Google Gemini, OpenAI Responses, and Anthropic Messages, layered TOML configuration, SQLite session persistence with advisory flock leases, and out-of-process JSON-RPC 2.0 plugins.
- Auto-enabled official plugins cover file and shell tools (`ox-plugin-tools`), compaction (`ox-plugin-compaction`), guard and auto-classifier policies (`ox-plugin-guard`), MCP bridging (`ox-plugin-mcp`), usage telemetry (`ox-plugin-stats`), and a shared statusline daemon (`ox-plugin-statusline`), alongside external memory (`ox-plugin-memory`) and native resource packages (`packages/default/package.toml`).
- Interactive terminal UI (`ox-tui`) ships with non-blocking plugin startup, `/mode` and `Shift+Tab` session switching, session-cached permission prompts, concurrent `/side` chat and `/btw` overlays, a `/diff` Git sidebar, `/doctor` and `/plugin` inspectors, `/recap`, and a bottom background task strip.
- Native Agent Client Protocol stdio server (`ox acp`) provides full ACP session lifecycle management, concurrent per-session workers with FIFO queueing and mid-turn steering, session modes and `configOptions`, cached permissions, and headless slash-command execution.
- Unix-only support (Linux `x86_64` and macOS `aarch64`) with hardened file, socket, HTTP redirect, terminal-escape, and diagnostic-redaction security, distributed as attested `.tar.gz` archives, a Homebrew formula, and Nix flake packages with a Home Manager module.

### Breaking changes

- _(architecture)_ Clean-slate rewrite from `v0.1.0-alpha.*` (archived at [hakulattic/oxide-code-v0.1](https://github.com/hakulattic/oxide-code-v0.1)): layered TOML configuration with drop-in directories and `models.toml` overlays, a new SQLite `sessions.db` schema, and out-of-process JSON-RPC 2.0 plugins replace the v0.1 configuration layout, session database, and built-in subsystem wiring ([#919](https://github.com/hakulab/oxide-code/pull/919), [#935](https://github.com/hakulab/oxide-code/pull/935), [#956](https://github.com/hakulab/oxide-code/pull/956), [#1002](https://github.com/hakulab/oxide-code/pull/1002), [#1505](https://github.com/hakulab/oxide-code/pull/1505), [#1699](https://github.com/hakulab/oxide-code/pull/1699))
- _(platform)_ Drop Windows support and Windows `.zip` release archives, publishing `.tar.gz` archives for Linux (`x86_64-unknown-linux-gnu`) and macOS (`aarch64-apple-darwin`) only ([#1296](https://github.com/hakulab/oxide-code/pull/1296))
- _(plugins,memory)_ Move file and shell tools (`ox-plugin-tools`), compaction (`ox-plugin-compaction`), telemetry (`ox-plugin-stats` in `stats.db`), statusline rendering (`ox-plugin-statusline`), and memory (external `ox-plugin-memory` from `hakulab/agent-memory`) out of `ox-core` into auto-enabled plugins, require `protocol_version` or `supported_protocol_versions` in plugin manifests, and require an explicit `read_only` flag on tool definitions ([#1293](https://github.com/hakulab/oxide-code/pull/1293), [#1294](https://github.com/hakulab/oxide-code/pull/1294), [#1367](https://github.com/hakulab/oxide-code/pull/1367), [#1512](https://github.com/hakulab/oxide-code/pull/1512), [#1567](https://github.com/hakulab/oxide-code/pull/1567), [#1591](https://github.com/hakulab/oxide-code/pull/1591), [#1757](https://github.com/hakulab/oxide-code/pull/1757))
- _(permissions)_ Default sessions to `Manual` mode when no permission classifier or `PermissionRequest` hook is active, hiding `Auto` from `/mode` and `Shift+Tab` until a classifier is registered ([#1650](https://github.com/hakulab/oxide-code/pull/1650))
- _(config,models,skills)_ Use unified agent profiles across `config.toml` and `profiles/`, native resource packages via `packages/<name>/package.toml` and Nix `ox-resources` / `defaultResources`, kebab-case `SKILL.md` frontmatter keys, `matchers` glob lists on hooks, and an updated built-in model catalog with `gemini-helium`, `GPT-6.3 Astra`, `GPT-6.1 Terra`, and explicit per-model `supported_efforts` ([#1468](https://github.com/hakulab/oxide-code/pull/1468), [#1470](https://github.com/hakulab/oxide-code/pull/1470), [#1502](https://github.com/hakulab/oxide-code/pull/1502), [#1503](https://github.com/hakulab/oxide-code/pull/1503), [#1709](https://github.com/hakulab/oxide-code/pull/1709), [#1731](https://github.com/hakulab/oxide-code/pull/1731))

### Added

#### Core and Providers

- _(core)_ Minimal, TUI-free Rust core (`ox-core`) with multi-turn agent loops via `ox run` and `ox complete`, unified session modes, and session-cached 4-option permission gates ([#919](https://github.com/hakulab/oxide-code/pull/919), [#934](https://github.com/hakulab/oxide-code/pull/934), [#1620](https://github.com/hakulab/oxide-code/pull/1620), [#1650](https://github.com/hakulab/oxide-code/pull/1650), [#1676](https://github.com/hakulab/oxide-code/pull/1676))
- _(core)_ Unified agent profile resolution, one-shot and persistent peer subagent teams, and cross-process Unix-socket peer IPC via `ox sessions live` and `/peers` ([#983](https://github.com/hakulab/oxide-code/pull/983), [#1468](https://github.com/hakulab/oxide-code/pull/1468), [#1497](https://github.com/hakulab/oxide-code/pull/1497), [#1498](https://github.com/hakulab/oxide-code/pull/1498), [#1539](https://github.com/hakulab/oxide-code/pull/1539), [#1565](https://github.com/hakulab/oxide-code/pull/1565))
- _(core)_ Project root trust, `AGENTS.md` instruction loading, and named system prompt sections with water-filling token budgets ([#976](https://github.com/hakulab/oxide-code/pull/976), [#986](https://github.com/hakulab/oxide-code/pull/986), [#1120](https://github.com/hakulab/oxide-code/pull/1120), [#1467](https://github.com/hakulab/oxide-code/pull/1467))
- _(client)_ Native streaming clients for Google Gemini, OpenAI Responses, and Anthropic Messages with reasoning effort, redacted reasoning replay, prompt cache accounting, custom `[models.pricing]`, and multimodal attachments ([#926](https://github.com/hakulab/oxide-code/pull/926), [#928](https://github.com/hakulab/oxide-code/pull/928), [#936](https://github.com/hakulab/oxide-code/pull/936), [#1047](https://github.com/hakulab/oxide-code/pull/1047), [#1469](https://github.com/hakulab/oxide-code/pull/1469))
- _(client)_ JSON `auth_command` credentials with TTL caching and HTTP 401 refresh, per-provider retries and timeouts, `extra_ca_certs` TLS verification, and same-origin `307` / `308` redirect enforcement ([#975](https://github.com/hakulab/oxide-code/pull/975), [#1531](https://github.com/hakulab/oxide-code/pull/1531), [#1667](https://github.com/hakulab/oxide-code/pull/1667), [#1747](https://github.com/hakulab/oxide-code/pull/1747))

#### Sessions and Configuration

- _(config)_ Layered TOML configuration with `config.d/*.toml` drop-ins, inline `[mcp]` and `[guard]` tables, `package_roots`, and partial `models.toml` overlays with `extends` inheritance and slash-suffix model lookup ([#957](https://github.com/hakulab/oxide-code/pull/957), [#1000](https://github.com/hakulab/oxide-code/pull/1000), [#1002](https://github.com/hakulab/oxide-code/pull/1002), [#1675](https://github.com/hakulab/oxide-code/pull/1675), [#1677](https://github.com/hakulab/oxide-code/pull/1677))
- _(skills)_ Native resource packages via `packages/default/package.toml` with SemVer `min_ox_version` checks, the bundled `/feedback` skill, and deterministic `SKILL.md` discovery across XDG paths and `~/.agents/skills` ([#970](https://github.com/hakulab/oxide-code/pull/970), [#1519](https://github.com/hakulab/oxide-code/pull/1519), [#1673](https://github.com/hakulab/oxide-code/pull/1673), [#1709](https://github.com/hakulab/oxide-code/pull/1709))
- _(session)_ SQLite session persistence (`sessions.db`) with advisory flock leases (`<canonical-db>.leases/`), atomic concurrent-write conflict detection, parent-child session trees, fork, collapse, message-ID `/rewind`, archiving and unarchiving, and `ox sessions prune` / `vacuum` ([#935](https://github.com/hakulab/oxide-code/pull/935), [#1025](https://github.com/hakulab/oxide-code/pull/1025), [#1510](https://github.com/hakulab/oxide-code/pull/1510), [#1699](https://github.com/hakulab/oxide-code/pull/1699), [#1700](https://github.com/hakulab/oxide-code/pull/1700), [#1750](https://github.com/hakulab/oxide-code/pull/1750), [#1760](https://github.com/hakulab/oxide-code/pull/1760))
- _(session)_ Multimodal attachment hydration, mid-turn steering queues, automatic and idle compaction (`[compaction].idle_timeout_secs`), and cache-safe `/recap` summaries ([#1043](https://github.com/hakulab/oxide-code/pull/1043), [#1089](https://github.com/hakulab/oxide-code/pull/1089), [#1701](https://github.com/hakulab/oxide-code/pull/1701), [#1716](https://github.com/hakulab/oxide-code/pull/1716), [#1737](https://github.com/hakulab/oxide-code/pull/1737), [#1755](https://github.com/hakulab/oxide-code/pull/1755))

#### Interactive TUI

- _(tui)_ Non-blocking plugin startup with prompt queueing, incremental Markdown rendering with hanging list indents and clickable code block copy buttons, composable TOML themes, orthogonal glyph / layout presets, and runtime `/model`, `/effort`, `/theme`, and `/mode` switchers ([#946](https://github.com/hakulab/oxide-code/pull/946), [#966](https://github.com/hakulab/oxide-code/pull/966), [#1355](https://github.com/hakulab/oxide-code/pull/1355), [#1608](https://github.com/hakulab/oxide-code/pull/1608), [#1619](https://github.com/hakulab/oxide-code/pull/1619), [#1697](https://github.com/hakulab/oxide-code/pull/1697), [#1705](https://github.com/hakulab/oxide-code/pull/1705), [#1711](https://github.com/hakulab/oxide-code/pull/1711), [#1769](https://github.com/hakulab/oxide-code/pull/1769))
- _(tui)_ Concurrent `/side` chat pane (`Alt+S`), `/btw` overlay, right-hand `/diff` Git sidebar (`Ctrl+X Ctrl+D`), collapsible compaction summary cards, `/resume` history tree, `/context`, `/doctor`, and `/plugin` inspectors, and a bottom background task strip with fullscreen task preview ([#1499](https://github.com/hakulab/oxide-code/pull/1499), [#1570](https://github.com/hakulab/oxide-code/pull/1570), [#1621](https://github.com/hakulab/oxide-code/pull/1621), [#1625](https://github.com/hakulab/oxide-code/pull/1625), [#1669](https://github.com/hakulab/oxide-code/pull/1669))
- _(tui)_ Clickable notice bar, readline editing with folded pastes, steering interrupt and interactive rewind, and terminal-escape sanitization across all render paths ([#1020](https://github.com/hakulab/oxide-code/pull/1020), [#1050](https://github.com/hakulab/oxide-code/pull/1050), [#1618](https://github.com/hakulab/oxide-code/pull/1618), [#1722](https://github.com/hakulab/oxide-code/pull/1722))

#### Extensions and Official Plugins

- _(extensions)_ Full-duplex stdio JSON-RPC 2.0 plugin host with protocol capability negotiation, automatic crash recovery, `$/cancelRequest` cancellation, configurable `startup_timeout_ms`, structured `host/log` diagnostics, `ox plugin test` conformance harness, and lifecycle hooks ([#944](https://github.com/hakulab/oxide-code/pull/944), [#956](https://github.com/hakulab/oxide-code/pull/956), [#1362](https://github.com/hakulab/oxide-code/pull/1362), [#1470](https://github.com/hakulab/oxide-code/pull/1470), [#1537](https://github.com/hakulab/oxide-code/pull/1537), [#1541](https://github.com/hakulab/oxide-code/pull/1541), [#1577](https://github.com/hakulab/oxide-code/pull/1577), [#1703](https://github.com/hakulab/oxide-code/pull/1703), [#1733](https://github.com/hakulab/oxide-code/pull/1733))

- _(plugins)_ Bundled official plugins:

  - `ox-plugin-tools` for file, search, and background shell tools ([#1367](https://github.com/hakulab/oxide-code/pull/1367), [#1578](https://github.com/hakulab/oxide-code/pull/1578))
  - `ox-plugin-compaction` for conversation summarization ([#1122](https://github.com/hakulab/oxide-code/pull/1122))
  - `ox-plugin-guard` with tri-state `[file_edits]` rules, `[auto_classifier]`, and prompt / agent hooks ([#1475](https://github.com/hakulab/oxide-code/pull/1475), [#1670](https://github.com/hakulab/oxide-code/pull/1670), [#1692](https://github.com/hakulab/oxide-code/pull/1692))
  - `ox-plugin-mcp` for concurrent stdio / HTTP MCP bridging with per-server restart and enterprise TLS / auth ([#959](https://github.com/hakulab/oxide-code/pull/959), [#1466](https://github.com/hakulab/oxide-code/pull/1466), [#1592](https://github.com/hakulab/oxide-code/pull/1592))
  - `ox-plugin-stats` with a tabbed fullscreen `/stats` view backed by `stats.db` ([#1078](https://github.com/hakulab/oxide-code/pull/1078), [#1122](https://github.com/hakulab/oxide-code/pull/1122), [#1382](https://github.com/hakulab/oxide-code/pull/1382))
  - `ox-plugin-statusline` as a shared Unix-socket daemon renderer ([#1287](https://github.com/hakulab/oxide-code/pull/1287))

#### Agent Client Protocol

- _(acp)_ Native Agent Client Protocol stdio server (`ox acp`) with shared SQLite session persistence, full ACP session lifecycle management, concurrent per-session workers with FIFO prompt queueing and `_session/steering`, session `modes` and `configOptions`, 4-option cached `session/request_permission` prompts, `available_commands_update` with headless slash-command execution, multimodal attachments, and structured `diff`, `locations`, and `usage_update` payloads ([#982](https://github.com/hakulab/oxide-code/pull/982), [#1606](https://github.com/hakulab/oxide-code/pull/1606), [#1643](https://github.com/hakulab/oxide-code/pull/1643), [#1671](https://github.com/hakulab/oxide-code/pull/1671), [#1676](https://github.com/hakulab/oxide-code/pull/1676), [#1678](https://github.com/hakulab/oxide-code/pull/1678), [#1681](https://github.com/hakulab/oxide-code/pull/1681), [#1685](https://github.com/hakulab/oxide-code/pull/1685))

#### CLI and Packaging

- _(cli)_ `ox doctor` (`--json`) diagnostics with secret redaction, panic-safe crash reporting with `/feedback` guidance, rotating file logging, and standardized `--version` / `--help` across all official plugins ([#1535](https://github.com/hakulab/oxide-code/pull/1535), [#1698](https://github.com/hakulab/oxide-code/pull/1698), [#1756](https://github.com/hakulab/oxide-code/pull/1756), [#1765](https://github.com/hakulab/oxide-code/pull/1765))
- _(nix)_ Nix flake packages bundling `ox`, the official plugins, `ox-resources`, and `agent-memory` pinned to `v0.1.0`, plus an overlay and the `programs.oxide-code` Home Manager module ([#971](https://github.com/hakulab/oxide-code/pull/971), [#1286](https://github.com/hakulab/oxide-code/pull/1286), [#1767](https://github.com/hakulab/oxide-code/pull/1767))

### Changed

- _(tui)_ Polish TUI layout and ergonomics ([#1769](https://github.com/hakulab/oxide-code/pull/1769)):

  - Add hanging indentation and `q close` footer hints in `/diff`, 1-column spacing between the main pane and side panes (`/diff` and Side Chat), cumulative hanging indentation on Markdown lists, and an optional top spacer above contextual `Tip:` hints
  - Show visible text cursors in searchable picker and inline rename inputs, suppress the transient startup `[MANUAL]` badge while plugins load, and truncate notice-bar messages without dropping action hints

- _(core,plugins,tui)_ Tune workspace defaults for daily use ([#1680](https://github.com/hakulab/oxide-code/pull/1680)):

  - Leave `max_turns` unlimited by default, cap auto-compaction at `min(80%, 400k)`, and use 4 HTTP retries with a 1 s base delay
  - Leave outer RPC timeouts uncapped for `compaction` and `mcp` plugins, set a 30 s MCP startup timeout, default the guard auto-classifier to 1,024 tokens and 15 s, and cap TUI `@` file walks at 5,000 entries

[0.2.0]: https://github.com/hakulab/oxide-code/releases/tag/v0.2.0

## [0.2.0-rc.3] - 2026-12-20

### Highlights

- The built-in `gemini-4-hydrogen` model entry is replaced with `gemini-helium` (`Gemini Helium`), and plugin manifests must now declare `protocol_version` or `supported_protocol_versions`.
- Session persistence and concurrency are hardened with advisory flock-based session leases (`<canonical-db>.leases/`), atomic concurrent-write conflict detection, interactive turn persistence across `/clear` and session switches, and explicit compaction-summary and message-ID `/rewind` targeting.
- Plugin, hook, and protocol reliability expands with configurable `[[plugins]].startup_timeout_ms` (delegating MCP initialization timeouts to `ox-plugin-mcp`), FIFO queuing for interleaved peer JSON-RPC callbacks, read-only crash-recovery replay guards, `PreToolUse` enforcement on `host/invoke_tool`, and `UserPromptSubmit` validation on user steering.
- Security and TUI ergonomics tighten across same-origin `307` / `308` HTTP redirect enforcement, secret redaction in config, profile, MCP, and `ox doctor` diagnostics, scrollable permission and confirmation overlays, memory-bounded `!` shell and statusline output, and per-session file-read tracking in `ox-plugin-tools`.

### Breaking changes

- _(models)_ Replace the built-in `gemini-4-hydrogen` (`Gemini 4 Hydrogen`) catalog entry with `gemini-helium` (`Gemini Helium`) while keeping all model metadata unchanged, requiring configurations, profiles, and callers referencing `gemini-4-hydrogen` to switch to `gemini-helium` ([#1731](https://github.com/hakulab/oxide-code/pull/1731))
- _(protocol)_ Reject versionless plugin manifests that omit both `protocol_version` and `supported_protocol_versions` ([#1757](https://github.com/hakulab/oxide-code/pull/1757))

### Added

- _(session)_ Add advisory flock-based session leases (`<canonical-db>.leases/`) and atomic concurrent-write conflict detection for `sessions.db` to protect active TUI, ACP, and subagent sessions from concurrent mutation and pruning, make `ox sessions prune --dry-run` read-only without creating missing databases, and fail closed when liveness cannot be verified ([#1760](https://github.com/hakulab/oxide-code/pull/1760))
- _(plugins)_ Add optional `startup_timeout_ms` to `[[plugins]]` configuration (with `0` disabling the host-side `initialize` timeout while keeping `shutdown` bounded), defaulting the official `mcp` plugin to `startup_timeout_ms = 0` when `timeout_ms` is unset or `0` so per-server `ox-plugin-mcp` timeouts govern startup ([#1733](https://github.com/hakulab/oxide-code/pull/1733))

### Changed

- _(plugins)_ Standardize `--version` and `--help` CLI parsing across all official plugins ([#1765](https://github.com/hakulab/oxide-code/pull/1765))
- _(docs,tui)_ Align reference documentation, architecture overview, wire protocol docs, migration guides (including `/rewind` deletion and fork semantics and safe session re-imports), and plugin READMEs with shipped runtime behavior, gate workspace and bundled package version parity in the release workflow, and speed up the animated hero demo typing cadence while eliminating preview clock drift ([#1734](https://github.com/hakulab/oxide-code/pull/1734), [#1738](https://github.com/hakulab/oxide-code/pull/1738), [#1739](https://github.com/hakulab/oxide-code/pull/1739), [#1745](https://github.com/hakulab/oxide-code/pull/1745), [#1751](https://github.com/hakulab/oxide-code/pull/1751), [#1754](https://github.com/hakulab/oxide-code/pull/1754), [#1765](https://github.com/hakulab/oxide-code/pull/1765))

### Fixed

- _(tui)_ Persist completed interactive turns to SQLite, flush unsaved turns before `/clear`, `/archive`, `/resume`, and `/fork`, bind `/clear` to a fresh persisted session, block session switches, rewinds, and forks during active turns, prevent resuming a session already attached to an open side chat, and skip idle compaction while the rewind picker is open ([#1750](https://github.com/hakulab/oxide-code/pull/1750))
- _(tui)_ Fix plugin view resize round-trip races, make overflowing confirmation and permission overlays scrollable with `PageUp` / `PageDown` while rendering serialized tool arguments as literal inline code, bound `!` local shell and `git diff` output in memory, preserve folded pastes across clear-and-undo and kill-and-yank, sanitize diff body lines against terminal escape sequences, ignore `Super` / `Meta` / `Hyper` modifiers in task controls, accept shifted `G` in `/diff`, avoid unnecessary separator overflow on fitting permission prompts, and disable reasoning with a 2,048-token output budget for `/recap` ([#1736](https://github.com/hakulab/oxide-code/pull/1736), [#1744](https://github.com/hakulab/oxide-code/pull/1744), [#1758](https://github.com/hakulab/oxide-code/pull/1758), [#1762](https://github.com/hakulab/oxide-code/pull/1762))
- _(compaction,tui,acp)_ Represent compaction summaries explicitly and target persisted `/rewind` by message ID so literal `<compaction-summary>` text in user prompts cannot shift turn numbering, preserve prompt token breakdowns and post-compaction statusline context estimates across compaction, reset context fill on every successful rewind, report the configured `keep_recent_tokens` window when nothing can be compacted, skip failed skill loads during compaction, keep original history when automatic compaction persistence fails without tripping the breaker when no compactor plugin is loaded, and restrict archived-transcript pointer rewriting on fork to the trailing host-generated pointer ([#1737](https://github.com/hakulab/oxide-code/pull/1737), [#1755](https://github.com/hakulab/oxide-code/pull/1755))
- _(core,hooks,protocol)_ Drop prompts rejected by `UserPromptSubmit` hooks from TUI transcript, side chat, and ACP history, run `UserPromptSubmit` hooks on user-originated mid-turn steering (exempting peer mail), enforce `PreToolUse` hooks on `host/invoke_tool` and re-read live tool definitions afterward, revalidate plugin tool availability and `read_only` status across restarts, publish plugin reload state atomically, make `SessionStart` and `UserPromptSubmit` hooks cancellable, refresh `{{model}}` in the system prompt on model switches and compaction, preserve `[attachments] policy = "error"` across uncataloged model switches and forked subagents, reject unconstrained-to-constrained wire schema narrowing, and clean up teams and plugins when headless session startup fails ([#1757](https://github.com/hakulab/oxide-code/pull/1757), [#1759](https://github.com/hakulab/oxide-code/pull/1759), [#1761](https://github.com/hakulab/oxide-code/pull/1761), [#1763](https://github.com/hakulab/oxide-code/pull/1763), [#1764](https://github.com/hakulab/oxide-code/pull/1764))
- _(core,doctor)_ Redact raw TOML excerpts and quoted string literals from config and profile parse errors, redact plugin command arguments in `ox doctor`, open instruction, prompt override, and skill files non-blockingly so FIFOs fail cleanly, tighten symlink-safe lock-file opens, honor empty `tools:` frontmatter as an empty allowlist, and ignore unknown nested YAML metadata in `SKILL.md` while rejecting empty or sequence values on scalar skill fields ([#1756](https://github.com/hakulab/oxide-code/pull/1756), [#1763](https://github.com/hakulab/oxide-code/pull/1763))
- _(client,acp,jsonrpc)_ Restrict HTTP redirects in provider clients and `ox-plugin-mcp` to same-origin `307` and `308` responses, bound multi-line SSE event sizes and streaming HTTP error bodies, let higher-priority per-request credentials suppress conflicting static auth headers in `extra_headers`, queue interleaved incoming JSON-RPC requests in FIFO order while awaiting peer responses, restrict automatic crash-recovery replay to unsent or explicitly read-only plugin RPCs after rechecking the restarted manifest, preserve Unix-socket idle deadlines across transient accept failures, isolate per-session ACP plugin context, validate ACP permission responses against offered options, keep background plugin permission routing active during idle commands, serialize ACP session close tasks, enforce `[attachments] policy = "error"` for uncataloged ACP models, and snapshot per-turn model pricing at turn start ([#1747](https://github.com/hakulab/oxide-code/pull/1747), [#1748](https://github.com/hakulab/oxide-code/pull/1748), [#1752](https://github.com/hakulab/oxide-code/pull/1752), [#1753](https://github.com/hakulab/oxide-code/pull/1753))
- _(plugins)_ Isolate file read tracking per session and serialize mutations with atomic no-clobber creation in `ox-plugin-tools`, reject unresolved `..` paths, dangling-symlink parents, and overlapping ambiguous edits when `replace_all` is false, fix background task output reader shutdown and cancellation propagation, match `PromptWait` rules on `wait_kind` and expand `~` only in policy patterns while normalizing repeated slashes in `ox-plugin-guard`, reject trailing underscores in `ox-plugin-mcp` server names, fall back to `structuredContent` when tool `content` is empty, redact string literals in `ox-plugin-mcp` config parse errors and drop auth-helper stderr from diagnostics, and bound retained custom command output to 64 KiB in `ox-plugin-statusline` ([#1746](https://github.com/hakulab/oxide-code/pull/1746), [#1747](https://github.com/hakulab/oxide-code/pull/1747), [#1756](https://github.com/hakulab/oxide-code/pull/1756), [#1765](https://github.com/hakulab/oxide-code/pull/1765))

[0.2.0-rc.3]: https://github.com/hakulab/oxide-code/compare/v0.2.0-rc.2...v0.2.0-rc.3

## [0.2.0-rc.2] - 2026-12-18

### Highlights

- Native resource packages (`packages/default/` with `package.toml` manifests and SemVer `min_ox_version` checks) replace legacy bundled skill paths, unifying bundled resources across release archives, XDG data directories, and Nix (`ox-resources` / `defaultResources`).
- Session lifecycle expands with archiving and unarchiving (`ox sessions archive` / `unarchive`, `/archive`, `/unarchive`, `/resume` `Ctrl+A` and `Shift+Tab`, and `OX_SESSION_ID`), `ox sessions prune` / `vacuum`, idle auto-compaction (`[compaction].idle_timeout_secs`), and cache-safe `/recap` with opt-in `[tui.recap]` on return.
- Interactive TUI ergonomics and diagnostics add clickable Markdown code block copy buttons with inline 2 s copied feedback, fullscreen plugin view clipboard copy (`c` / `y`), panic-safe crash reporting with `/feedback` guidance, and `ox doctor` missing-config path and credential-source checks.
- Multi-round security and correctness hardening spans terminal-escape sanitization across all TUI render paths, non-blocking async manual `/compact`, structured `host/log` plugin diagnostics with MCP stderr isolation, ACP session command and cancellation fixes, and non-weakening Layer 2 `ox-plugin-guard` overlays.

### Breaking changes

- _(config,nix)_ Replace legacy bundled skill paths (`ox/skills`) with native `ox` resource packages (`packages/<name>/package.toml`) discovered across `<exe-dir>/packages/*`, `<exe-dir>/../share/ox/packages/*`, `$XDG_DATA_DIRS/ox/packages/*`, and `$XDG_DATA_HOME/ox/packages/*`, renaming Nix `ox-skills` to `ox-resources` and Home Manager `defaultSkills` to `defaultResources` ([#1709](https://github.com/hakulab/oxide-code/pull/1709))
- _(session)_ Add `archived_at` in place to the pre-1.0 `v1` `sessions.db` schema without a migration path (pre-`v0.2.0-rc.2` databases must be recreated or updated with `ALTER TABLE sessions ADD COLUMN archived_at INTEGER`) ([#1699](https://github.com/hakulab/oxide-code/pull/1699), [#1706](https://github.com/hakulab/oxide-code/pull/1706))
- _(guard)_ Switch `ox-plugin-guard` `[file_edits]` to a tri-state policy (`deny_paths` > `ask_paths` > `allow_paths`), moving built-in protected paths (`**/.git/hooks/**`, `**/.ox/**`, and `~/.ssh/**`) from `deny_paths` to `ask_paths`, and enforce non-weakening Layer 2 `--overlay` rules for `[file_edits]` and `[auto_classifier]` ([#1692](https://github.com/hakulab/oxide-code/pull/1692), [#1712](https://github.com/hakulab/oxide-code/pull/1712), [#1720](https://github.com/hakulab/oxide-code/pull/1720))

### Added

- _(session,cli,tui)_ Add session archiving and unarchiving (`ox sessions archive`, `ox sessions unarchive`, `ox sessions list --archived` / `--all`, `/archive`, `/unarchive`, `/resume` `Ctrl+A` and `Shift+Tab`, and `OX_SESSION_ID` injection in `bash` executions) alongside `ox sessions prune` and `ox sessions vacuum`, with `ox doctor` warning when SQLite `-wal` files reach `64 MiB` ([#1699](https://github.com/hakulab/oxide-code/pull/1699), [#1700](https://github.com/hakulab/oxide-code/pull/1700), [#1706](https://github.com/hakulab/oxide-code/pull/1706))
- _(core,tui)_ Add idle auto-compaction (`[compaction].idle_timeout_secs`) and cache-safe `/recap` session summaries with opt-in `[tui.recap]` cards on return ([#1701](https://github.com/hakulab/oxide-code/pull/1701), [#1716](https://github.com/hakulab/oxide-code/pull/1716))
- _(tui)_ Add clickable copy buttons on Markdown fenced code block headers with 2 s inline copied feedback across the transcript, Side Chat, and task preview, plus fullscreen plugin view clipboard copy (`c` / `y`) with transient footer feedback ([#1697](https://github.com/hakulab/oxide-code/pull/1697), [#1705](https://github.com/hakulab/oxide-code/pull/1705), [#1711](https://github.com/hakulab/oxide-code/pull/1711))
- _(config)_ Add native resource package manifests (`package.toml`) with metadata fields and SemVer `min_ox_version` compatibility checks reported in logs and `ox doctor` ([#1709](https://github.com/hakulab/oxide-code/pull/1709))
- _(ox)_ Add panic-safe crash reporting with `/feedback` guidance, propagate `OX_VERSION` to plugins, report the expected config path and missing provider credential sources in `ox doctor`, and clarify zero-config `--model` guidance ([#1698](https://github.com/hakulab/oxide-code/pull/1698), [#1704](https://github.com/hakulab/oxide-code/pull/1704), [#1715](https://github.com/hakulab/oxide-code/pull/1715))

### Changed

- _(core,mcp)_ Replace unconditional `WARN`-level plugin stderr logging with `INFO`-level stderr capture (retaining a bounded crash tail), structured `host/log` notifications, and isolated child stderr capture in `ox-plugin-mcp` ([#1696](https://github.com/hakulab/oxide-code/pull/1696), [#1703](https://github.com/hakulab/oxide-code/pull/1703))
- _(protocol,tools,acp)_ Carry structured `start_line`, `old_text`, and `new_text` fields in `diff` display blocks for lossless ACP diff payloads ([#1693](https://github.com/hakulab/oxide-code/pull/1693))
- _(docs,tui)_ Add the `/recap` TUI preview scene, tighten and deduplicate reference docs, and polish Starlight table wrapping, Mermaid labels, and the migration comparison table ([#1707](https://github.com/hakulab/oxide-code/pull/1707), [#1708](https://github.com/hakulab/oxide-code/pull/1708), [#1719](https://github.com/hakulab/oxide-code/pull/1719), [#1724](https://github.com/hakulab/oxide-code/pull/1724))

### Fixed

- _(tui)_ Sanitize terminal escape and control sequences across all transcript, overlay, picker, and single-line widget render paths, make manual `/compact` non-blocking and async, bound external custom statusline command execution, fix incremental streaming Markdown cache edge cases, prevent permission-prompt preemption by fullscreen views, and distinguish empty clipboards from missing clipboard tools on Wayland and X11 ([#1716](https://github.com/hakulab/oxide-code/pull/1716), [#1722](https://github.com/hakulab/oxide-code/pull/1722), [#1725](https://github.com/hakulab/oxide-code/pull/1725))
- _(core,ox)_ Prevent streaming token and cost overcounting by recording turn usage once per completed turn, generate unique synthetic tool-call IDs and flush EOF usage in Gemini streaming, guard auto-compaction when the effective threshold is zero, surface full HTTP error chains, refresh subagent attachment resolvers on model switches, reload plugin protocol state atomically, propagate `session_id` on `PreCompact` and `SubagentStop` hooks, preserve profile `system_prompt` across plugin rebuilds, and gate `invoke_subagent` on the active tool registry ([#1714](https://github.com/hakulab/oxide-code/pull/1714), [#1721](https://github.com/hakulab/oxide-code/pull/1721))
- _(acp,ox)_ Service permission requests while idle during plugin commands, cancel in-flight `/doctor` and plugin commands cleanly on session cancellation or shutdown, share live model resolution with `host/complete`, support `config.d` directories in `/doctor`, refresh dynamic plugin prompt sections on MCP `service/restart`, and validate ACP `cwd` and config option inputs ([#1717](https://github.com/hakulab/oxide-code/pull/1717))
- _(plugins)_ Cap concurrent `ox-plugin-mcp` client shutdown at 5 s, and clean up background task reader tasks and cap `grep` line reads at 64 KiB in `ox-plugin-tools` ([#1712](https://github.com/hakulab/oxide-code/pull/1712))

[0.2.0-rc.2]: https://github.com/hakulab/oxide-code/compare/v0.2.0-rc.1...v0.2.0-rc.2

## [0.2.0-rc.1] - 2026-12-17

### Highlights

- `ox acp` gains full session lifecycle (`session/list`, `session/resume`, `session/fork`, and `session/close`), session modes and `configOptions`, a concurrent per-session server loop with FIFO prompt queueing and `_session/steering`, 4-option cached permissions with rich diff / location / usage updates, and `available_commands_update` with headless slash-command execution.
- `ox-plugin-guard` adds deterministic `[file_edits]` workspace rules with trusted project `.ox/guard.toml` layering, while `config.toml` now supports inline `[mcp]` and `[guard]` tables alongside partial `models.toml` overlays, slash-suffix model lookup, and inline model overrides.
- Workspace defaults are tuned for daily use (unlimited default turns, `min(80%, 400k)` auto-compaction ceiling, higher HTTP retries, and uncapped outer RPC timeouts for `compaction` and `mcp`), paired with 4-option session-cached TUI permissions, a collapsible `CompactionSummary` card, and non-disruptive busy-state `/compact` queueing and steering recovery.
- User-facing reference docs, plugin READMEs, the documentation site (narrower desktop TOC, build-time table sizing, footnote styling, and a dedicated migration section), and deterministic TUI previews with a human-paced hero demo are refreshed for `v0.2.0-rc.1`.

### Added

- _(acp)_ Implement full session lifecycle (`session/list` with keyset pagination and `cwd` filtering, `session/resume`, `session/fork`, and `session/close`), advertise session `modes` and `configOptions` (`mode`, `model`, and `thought_level`) with `session/set_mode`, `session/set_config_option`, and `exit_plan_mode` confirmation, and decouple the stdio loop into concurrent per-session workers with FIFO `session/prompt` queueing, per-session host callback isolation, and mid-turn `_session/steering` (`queue` and `interrupt`) ([#1671](https://github.com/hakulab/oxide-code/pull/1671), [#1678](https://github.com/hakulab/oxide-code/pull/1678), [#1681](https://github.com/hakulab/oxide-code/pull/1681))
- _(acp,core,tui)_ Advertise ACP `available_commands_update` (refreshing live sessions on plugin restarts) and execute cataloged headless slash commands in `ox acp`, running immediate commands (`/context`, `/doctor`, `/mode`, `/model`, `/effort`, and plugin display commands) mid-turn while queueing `/compact`, skills, and prompt commands behind active turns, and refresh open TUI `/context` overlays live on usage, compaction, or config updates ([#1685](https://github.com/hakulab/oxide-code/pull/1685))
- _(permissions,acp,tui)_ Add an ephemeral `SessionPermissionCache` with fail-closed tool and `bash` prefix rules, upgrading TUI and `ox acp` permission prompts to 4 options (`Allow once`, `Allow in this session` / `allow_always`, `Deny`, and `Deny in this session` / `reject_always`) with `Allow once` focused by default, and emit rich ACP `locations`, structured `diff` blocks, and `usage_update` / `session/prompt` usage payloads ([#1676](https://github.com/hakulab/oxide-code/pull/1676), [#1687](https://github.com/hakulab/oxide-code/pull/1687))
- _(guard)_ Add deterministic `[file_edits]` workspace rules to `ox-plugin-guard` for zero-latency `edit` and `write` approvals with symlink-safe path canonicalization, built-in protected `deny_paths` (`**/.git/hooks/**`, `**/.ox/**`, and `~/.ssh/**`), `*_append` extensions, repeatable `--config` flags, and trusted `<workdir>/.ox/guard.toml` layering that preserves global `deny_paths` ([#1670](https://github.com/hakulab/oxide-code/pull/1670))
- _(core,mcp)_ Support inline `[mcp]` and `[guard]` tables in `config.toml` (deep-merged across `package_roots`, `config.toml`, and `config.d/*.toml` with automatic plugin enablement) and add top-level `timeout_ms` and `startup_timeout_ms` defaults in `ox-plugin-mcp` ([#1677](https://github.com/hakulab/oxide-code/pull/1677))
- _(core)_ Add slash-segment suffix fallback for gateway-prefixed model IDs, partial `models.toml` overlays with explicit `extends` inheritance, and inline `extends`, `context_window`, and `pricing` overrides under `[models.<key>]` so custom or local models work without a separate `models.toml` ([#1675](https://github.com/hakulab/oxide-code/pull/1675))
- _(core)_ Discover user skills from `~/.agents/skills` (after `$XDG_CONFIG_HOME/ox/skills`), accept a single executable string or argv array for `HookConfig.command`, match `HookEvent::PromptWait` `matchers` against `wait_kind` (`idle_prompt` or `permission_confirm`), and ignore unknown YAML keys in Markdown profile frontmatter ([#1673](https://github.com/hakulab/oxide-code/pull/1673), [#1674](https://github.com/hakulab/oxide-code/pull/1674))
- _(tui)_ Render post-compaction summaries as a collapsible `CompactionSummary` card (toggleable with `Ctrl+O` or mouse click) while clearing prior turns on compact, supporting `<details>` Markdown export and active-window `/rewind` and fork targeting ([#1669](https://github.com/hakulab/oxide-code/pull/1669))

### Changed

- _(core,plugins,tui)_ Tune workspace defaults for daily use: unlimited default turn budget (`max_turns = None`), `min(80%, 400k)` auto-compaction ceiling (`threshold_tokens = 400_000`), 4 HTTP retries with 1 s base delay, 16,384 Anthropic fallback `max_tokens`, 500 ms process termination grace period, uncapped outer RPC timeouts for `compaction` and `mcp` plugins, 30 s MCP startup timeout, 1,024-token / 15 s guard auto-classifier defaults, and 5,000-entry TUI `@` file-walk cap ([#1680](https://github.com/hakulab/oxide-code/pull/1680))
- _(docs,tui)_ Standardize user-facing terminology, compact Mermaid diagrams, and titled code blocks across reference docs and plugin READMEs, refine the documentation site (accessible footnote styling, narrower desktop TOC with wider `50rem` content column, build-time table column sizing, and a landing-page **Switching from another harness?** section), and refresh all static and animated TUI previews including the `CompactionSummary` card, queued `/compact` notice, and human-paced hero demo ([#1682](https://github.com/hakulab/oxide-code/pull/1682), [#1683](https://github.com/hakulab/oxide-code/pull/1683), [#1684](https://github.com/hakulab/oxide-code/pull/1684), [#1686](https://github.com/hakulab/oxide-code/pull/1686), [#1687](https://github.com/hakulab/oxide-code/pull/1687))

### Fixed

- _(tui)_ Queue `/compact [focus]` while a turn is active with a persistent cancellable notice, route busy-state rejections to transient `NoticeBar` toasts, prevent non-permission overlays or `/btw` from overwriting an active permission prompt, and restore unconsumed user steering messages (excluding peer mail) back into the composer on turn end or interrupt ([#1679](https://github.com/hakulab/oxide-code/pull/1679))
- _(tui)_ Scroll multiline main and Side Chat composers with the cursor, slice long transcripts past 65,535 lines, close fullscreen views before showing blocking permission prompts, filter modified confirmation shortcuts, normalize Side Chat pastes, execute `ExactAndPrefix` chord fallbacks, snapshot `/mode` candidates against concurrent reloads, and highlight `/doctor` and `/plugin` inspector row gaps continuously ([#1655](https://github.com/hakulab/oxide-code/pull/1655), [#1658](https://github.com/hakulab/oxide-code/pull/1658), [#1687](https://github.com/hakulab/oxide-code/pull/1687))
- _(core,mcp)_ Switch `extra_ca_certs` to `tls_certs_only` across `ox-core` and `ox-plugin-mcp` to avoid macOS `-67901` certificate validity rejections on private CAs, and reject empty PEM bundles consistently ([#1667](https://github.com/hakulab/oxide-code/pull/1667))
- _(core)_ Flush in-run messages chronologically before mid-run compaction or steering persistence, detect premature EOF across Anthropic / OpenAI / Google SSE streams, retry HTTP `529`, include Google `thoughtsTokenCount` in output billing, skip unsigned Anthropic reasoning blocks, decode UTF-8 JSON / XML and converter `text/*` attachments, isolate one-shot subagent `send_message` tools, keep persistent teammates dynamically bound to live `SessionMode` across `Plan` mode, refresh live wires and attachment resolvers across plugin reloads and model switches, and propagate cancellation into plugin restarts ([#1656](https://github.com/hakulab/oxide-code/pull/1656), [#1661](https://github.com/hakulab/oxide-code/pull/1661))
- _(cli,acp,jsonrpc)_ Reject root chat flags passed before subcommands in `ox`, align non-ASCII session table columns by character width, isolate per-session `SessionMode` and dynamic host callback state in `ox acp`, reply cleanly to `shutdown` / EOF on ACP session persistence errors, preserve explicit JSON-RPC `null` values, cap NDJSON frames at 64 MiB, refuse symlink Unix-socket lock files with `O_NOFOLLOW`, derive concurrent request cancellation from a root shutdown token, return `-32600` for malformed in-flight ACP frames, and ignore relative XDG directory paths per the XDG spec ([#1656](https://github.com/hakulab/oxide-code/pull/1656), [#1657](https://github.com/hakulab/oxide-code/pull/1657), [#1660](https://github.com/hakulab/oxide-code/pull/1660))
- _(plugins)_ Open `read` targets non-blockingly in `ox-plugin-tools` (rejecting FIFOs), bound `bash_output` on UTF-8 boundaries while keeping newest stdout lines and cleaning up cancelled spill logs, strip prose-wrapped `<compaction-summary>` tags and reject unknown config keys or `max_tokens = 0` in `ox-plugin-compaction`, fix brace-adjacent template expansion and config validation in `ox-plugin-guard`, handle prompts-only MCP servers (`-32601` on `tools/list`), stale prompt responses, and shutdown races in `ox-plugin-mcp`, fix Tools average weighting, cost rounding, and 0-token streaks in `ox-plugin-stats`, and accept `--socket=PATH` and `--idle-timeout=SECS` in `ox-plugin-statusline` ([#1655](https://github.com/hakulab/oxide-code/pull/1655), [#1659](https://github.com/hakulab/oxide-code/pull/1659))

[0.2.0-rc.1]: https://github.com/hakulab/oxide-code/compare/v0.2.0-alpha.6...v0.2.0-rc.1

## [0.2.0-alpha.6] - 2026-12-16

### Highlights

- Unified `SessionMode` switching (`Auto`, `Plan`, `Manual`, and `YOLO`) arrives via `/mode` and `Shift+Tab`, paired with a safe `Manual` default when no permission classifier is active and an opt-in `[auto_classifier]` preset in `ox-plugin-guard`.
- Interactive TUI workflows expand with runtime session-only `/model`, `/effort`, and live-preview `/theme` switchers, a right-hand `/diff` Git sidebar (`Ctrl+X Ctrl+D`), an in-TUI `/doctor` overlay, and single-plugin or single-MCP-server restart in `/plugin`.
- `NoticeBar` moves above the composer with `ActivityIndicator` co-location and sequential toast playback, `BackgroundTaskStrip` switches to a vertical one-task-per-row layout, and `StatusLineInput.active_subagents` is renamed to `active_tasks`.
- `ox acp` now persists sessions in the shared SQLite `SessionStore` and implements `session/load` with history replay, interoperating directly with `ox chat` (`/resume`), `ox sessions`, and `ox run`.

### Breaking changes

- _(permissions)_ Default sessions to `Manual` mode when no active permission classifier (`capabilities.permission_classifier`) or `PermissionRequest` hook is registered, hiding `Auto` from `/mode` and `Shift+Tab` until a classifier is active and degrading unanswered mutating approvals in `Auto` mode to `Ask` ([#1650](https://github.com/hakulab/oxide-code/pull/1650))
- _(protocol)_ Rename `StatusLineInput.active_subagents` to `active_tasks` across `ox-protocol`, the v1 wire schema, `ox-tui`, and `ox-plugin-statusline` to reflect unified background tasks ([#1633](https://github.com/hakulab/oxide-code/pull/1633))

### Added

- _(core,tui)_ Add unified `SessionMode` switching (`Auto`, `Plan`, `Manual`, and `YOLO`) via `/mode` and `Shift+Tab` with read-only `Plan` enforcement, human-only `exit_plan_mode` confirmation, a high-contrast `YOLO` warning badge, and an opt-in `[auto_classifier]` preset in `ox-plugin-guard` supporting three-way `PermissionRequest` verdicts (`allow` / `deny` / `ask`), `session_modes` / `mutating_only` filters, `on_error = "ask"`, and live mode reconciliation on plugin load and single-plugin reload ([#1620](https://github.com/hakulab/oxide-code/pull/1620), [#1650](https://github.com/hakulab/oxide-code/pull/1650), [#1652](https://github.com/hakulab/oxide-code/pull/1652))
- _(acp)_ Persist `ox acp` sessions in the shared SQLite `SessionStore` (`sessions.db`, respecting `--no-session` and `--session-db`), implement `session/load` with history replay, auto-title sessions from the first text prompt, and defer prompt persistence on pre-output turn errors ([#1643](https://github.com/hakulab/oxide-code/pull/1643), [#1645](https://github.com/hakulab/oxide-code/pull/1645))
- _(tui)_ Add runtime session-only `/model` (`Alt+M`), `/effort` (`Alt+T`), and live-preview `/theme` switchers backed by `Overlay::Select`, with cross-provider wire rebuilding, automatic reasoning-effort clamping, and unified `config.toml` persistence hints in `NoticeBar` ([#1619](https://github.com/hakulab/oxide-code/pull/1619), [#1634](https://github.com/hakulab/oxide-code/pull/1634), [#1646](https://github.com/hakulab/oxide-code/pull/1646))
- _(tui)_ Add a right-hand `/diff` Git sidebar (`Ctrl+X Ctrl+D`, `[tui.layout].diff_pane`) sharing the `SidePane` split and narrow-terminal fullscreen layout with working-tree and `Branch vs main` (`Tab`) views, async post-tool refresh, and contrast-matched selected stats ([#1621](https://github.com/hakulab/oxide-code/pull/1621), [#1636](https://github.com/hakulab/oxide-code/pull/1636), [#1646](https://github.com/hakulab/oxide-code/pull/1646))
- _(tui,extensions)_ Add a shared `InspectorOverlay` powering `/plugin` and the new in-TUI `/doctor` diagnostics overlay (expandable details, `R` rerun, `c` clipboard copy), alongside single-plugin reload and the optional `service/restart` protocol capability implemented by `ox-plugin-mcp` to reconnect individual MCP servers without disturbing siblings ([#1625](https://github.com/hakulab/oxide-code/pull/1625), [#1634](https://github.com/hakulab/oxide-code/pull/1634))

### Changed

- _(tui)_ Replace the horizontal `BackgroundTaskStrip` with a vertical one-task-per-row list (`[tui.tasks].max_visible`, default `5`) with `↑/↓` navigation and overflow indicators, and move `NoticeBar` above the composer co-located with `ActivityIndicator` using a sequential toast queue with preemption and click actions ([#1618](https://github.com/hakulab/oxide-code/pull/1618), [#1633](https://github.com/hakulab/oxide-code/pull/1633))

### Fixed

- _(plugins)_ Align `ox-plugin-mcp` slash command invocation with `ox-protocol` DTOs (`key=value`, quoted, and positional argument parsing), release its bridge lock during upstream I/O, validate all `HookInput` fields and unknown config keys in `ox-plugin-guard` while parsing the last valid verdict block, preserve `stderr` and spill-log footers in `bash_output`, bound per-line `read` memory and report out-of-range offsets, validate `stats.db` schema versions in `ox-plugin-stats`, and coalesce concurrent `ox-plugin-statusline` command refreshes ([#1647](https://github.com/hakulab/oxide-code/pull/1647))
- _(core)_ Preserve `send_message` for persistent teammates under `read_only` and `Plan` mode, avoid duplicating pinned skills during auto-compaction without a prompt refresher, cap plugin `stderr` line reads at 64 KiB, reject `auto_compact_pct > 100` in TOML config, protect `ox-jsonrpc` cancellation tokens against duplicate in-flight request IDs, and return `-32600` (`INVALID_REQUEST`, preserving `id`) for valid non-request JSON in `ox-jsonrpc` and `ox-acp` ([#1648](https://github.com/hakulab/oxide-code/pull/1648), [#1652](https://github.com/hakulab/oxide-code/pull/1652))
- _(cli)_ Honor `[[plugins]]` `stats` `config.db_path` and `env.OX_STATS_DB` precedence in `ox doctor`, handle `SIGINT` / `SIGTERM` cancellation cleanly in `ox run`, and remove empty childless sessions created by failed or interrupted runs ([#1632](https://github.com/hakulab/oxide-code/pull/1632), [#1645](https://github.com/hakulab/oxide-code/pull/1645))
- _(tui)_ Clamp viewport scroll offsets across `/diff`, plugin views, and `/resume` previews so upward scrolling never stalls after terminal resize or shorter content refreshes ([#1646](https://github.com/hakulab/oxide-code/pull/1646))

[0.2.0-alpha.6]: https://github.com/hakulab/oxide-code/compare/v0.2.0-alpha.5...v0.2.0-alpha.6

## [0.2.0-alpha.5] - 2026-12-15

### Highlights

- Background execution unifies one-shot subagents, persistent teammates, and plugin background tasks (`bash` with `run_in_background`, `bash_output`, and `bash_stop`) in a bottom background task strip with a fullscreen preview for live output, cancellation, and inline follow-up messages.
- Interactive chat now enters the TUI immediately while plugins and MCP servers start concurrently in the background, queuing early prompts for automatic dispatch and surfacing startup, restart, and sub-service health through a unified clickable `NoticeBar` and live `/plugin` status overlay.
- `ox-plugin-tools` adds read-only `glob` and `grep` search tools alongside fail-closed `ToolSpec.read_only` filtering, while `ox-plugin-stats` takes ownership of usage and tool telemetry in `stats.db` via `TurnEnd` and `PostToolUse` hooks (removing host-owned `state.db`).
- `ox acp` hardens its protocol and permission model with spec-aligned `initialize` responses, bidirectional `session/request_permission` prompts, bounded cancellation drains, decoded base64 attachment size checks, and per-session `prompt/sections` refresh.

### Breaking changes

- _(stats)_ Remove host-owned `state.db` and `OX_STATE_DB` / `state_db_path` plugin plumbing, move usage and tool telemetry into `ox-plugin-stats` (`$XDG_STATE_HOME/ox/stats.db`, overridden by `config.db_path` or `OX_STATS_DB`) via `TurnEnd` and `PostToolUse` hooks, store TUI hints in `$XDG_STATE_HOME/ox/tui-hints.json`, and rename `ox doctor --state-db` to `--stats-db` ([#1591](https://github.com/hakulab/oxide-code/pull/1591))
- _(compaction)_ Remove `[compaction].mode` (`auto`, `confirm`, `manual`), the compaction confirmation overlay, and the 3-turn auto-compaction cooldown in favor of `[compaction].enabled`, `[compaction].max_attempts` (default `3`), and retryable automatic compaction with a high-water circuit breaker, and give `ox-core` sole ownership of the `<compaction-summary>` envelope while removing `active_skills` and `subagent_outputs` from `compaction/compact` RPC parameters ([#1562](https://github.com/hakulab/oxide-code/pull/1562), [#1583](https://github.com/hakulab/oxide-code/pull/1583))
- _(acp)_ Align `ox acp` `initialize` responses with the ACP specification by returning `agentInfo`, `agentCapabilities`, and `authMethods`, replacing the previous non-standard fields ([#1606](https://github.com/hakulab/oxide-code/pull/1606))
- _(protocol)_ Replace the hardcoded `MUTATING_TOOLS` blacklist with an explicit `read_only` flag on `ToolDefinition` (defaulting to `false` and mapped from MCP `annotations.readOnlyHint`), so read-only subagents and side chats fail closed on tools that do not declare `read_only: true` ([#1567](https://github.com/hakulab/oxide-code/pull/1567))

### Added

- _(tools)_ Add background `bash` execution (`run_in_background`, `description`), `bash_output`, and `bash_stop` to `ox-plugin-tools`, backed by a generic plugin background-task protocol (`capabilities.background_tasks`, `task/started`, `task/output`, `task/finished`, `task/cancel`) with host-attributed tracking, mailbox completion delivery, and clean process-group teardown ([#1577](https://github.com/hakulab/oxide-code/pull/1577), [#1587](https://github.com/hakulab/oxide-code/pull/1587), [#1594](https://github.com/hakulab/oxide-code/pull/1594))
- _(core)_ Unify one-shot background subagents and persistent peer teammates on `TeamHandle` across `ox chat` and `ox run`, adding `background`, `persistent`, `name`, `description`, and `notify_on_complete` arguments to `invoke_subagent` with mailbox completion delivery and child session persistence ([#1565](https://github.com/hakulab/oxide-code/pull/1565), [#1568](https://github.com/hakulab/oxide-code/pull/1568))
- _(tui)_ Move the unified background task strip below the composer for both subagents and plugin tasks with configurable `[tui.tasks].segments`, live elapsed time, model display names, keyboard (`↓`, `←/→`, `k`, `x`) and mouse selection, and a fullscreen task preview (`Enter` or click) supporting output scrolling, `Ctrl+O` tool expansion, `k` cancellation, and `m` inline subagent follow-up messaging ([#1570](https://github.com/hakulab/oxide-code/pull/1570), [#1572](https://github.com/hakulab/oxide-code/pull/1572), [#1603](https://github.com/hakulab/oxide-code/pull/1603))
- _(tui)_ Enter interactive chat immediately while plugins start concurrently in the background, queuing prompts submitted during startup or non-blocking `/plugin reload` for automatic dispatch with `Esc` cancellation ([#1608](https://github.com/hakulab/oxide-code/pull/1608))
- _(tui)_ Add a unified `NoticeCenter` and clickable `NoticeBar` below the input box for plugin loading, restart attempts, degraded or failed sub-services, unavailable plugins, quit confirmation, and clipboard copy feedback, paired with the live `/plugin` status overlay (`r` to reload in place) ([#1561](https://github.com/hakulab/oxide-code/pull/1561), [#1607](https://github.com/hakulab/oxide-code/pull/1607), [#1609](https://github.com/hakulab/oxide-code/pull/1609), [#1612](https://github.com/hakulab/oxide-code/pull/1612))
- _(tools)_ Add read-only `glob` and `grep` search tools to `ox-plugin-tools` with `.gitignore` awareness, regex and literal modes, context lines, binary file skipping, output bounds, and `ToolDisplay` rendering ([#1578](https://github.com/hakulab/oxide-code/pull/1578))
- _(acp)_ Add bidirectional `session/request_permission` prompts (`allow_once` / `reject_once`, fail-closed), `session/cancel` and `$/cancelRequest` handling with a bounded cancel drain, per-session `prompt/sections` refresh, rich `tool_call` / `tool_call_update` payloads, and capability-gated compaction updates to `ox acp` ([#1606](https://github.com/hakulab/oxide-code/pull/1606))
- _(protocol)_ Forward the workspace `trusted` flag on `tool/call`, `command/invoke`, `hook/invoke`, and `compaction/compact` RPC requests so plugins can enforce untrusted-workspace isolation across every capability surface ([#1558](https://github.com/hakulab/oxide-code/pull/1558), [#1571](https://github.com/hakulab/oxide-code/pull/1571))

### Changed

- _(mcp)_ Connect configured MCP servers concurrently with per-server `startup_timeout_ms` bounds, isolate individual server failures in `PluginManifest.services` (`ready`, `degraded`, `failed`) so healthy servers stay active, and spawn enabled workspace plugins in parallel ([#1592](https://github.com/hakulab/oxide-code/pull/1592))
- _(tui)_ Unify confirmation and permission overlays with wrapping action buttons and share full text-cursor editing and list navigation across `Select` and `Palette` overlays ([#1588](https://github.com/hakulab/oxide-code/pull/1588))
- _(core)_ Unify provider HTTP header precedence (`credential.headers` > `credential.token` > `extra_headers` > wire defaults) with case-insensitive replacement so dynamic `auth_command` headers override conflicting static `extra_headers` without duplicating headers ([#1559](https://github.com/hakulab/oxide-code/pull/1559), [#1569](https://github.com/hakulab/oxide-code/pull/1569))

### Fixed

- _(core)_ Prevent fail-open hooks from short-circuiting downstream hooks, decode `text/*` base64 attachments into text blocks across all provider wires, propagate parent cancellation to foreground subagents, and preserve `spec.profile` when `invoke_subagent` overrides the model ([#1582](https://github.com/hakulab/oxide-code/pull/1582), [#1610](https://github.com/hakulab/oxide-code/pull/1610))
- _(core)_ Restrict `read_only` subagents and side chats from invoking `invoke_subagent` and `send_message`, sync peer registry metadata on `/resume` and `/fork`, preserve unread mailbox messages across turn errors or cancellations, and track auto-compaction boundaries in persistent spawns ([#1560](https://github.com/hakulab/oxide-code/pull/1560))
- _(compaction)_ Prevent double `<compaction-summary>` wrapping and duplicated XML metadata blocks, gate project `.ox/prompts/compact.md` loading on workspace trust, budget serialized tool arguments and results fairly during summarization, and exclude failed tool calls from `<modified-files>` and `<read-files>` ([#1558](https://github.com/hakulab/oxide-code/pull/1558))
- _(acp)_ Enforce `attachment_max_bytes` against decoded base64 sizes for inline `image`, `audio`, and `resource.blob` blocks, and ignore stray late JSON-RPC response frames outside active prompts without emitting `-32700` parse errors ([#1611](https://github.com/hakulab/oxide-code/pull/1611), [#1614](https://github.com/hakulab/oxide-code/pull/1614))
- _(cli)_ Align `ox doctor -c` model catalog lookup with runtime XDG paths, include `models` and `guard` in the interactive workspace trust prompt, terminate timed-out `ox-plugin-statusline` segment command process groups cleanly, and unlock `flock` explicitly before dropping `SocketGuard` to avoid macOS `posix_spawn` lock retention ([#1605](https://github.com/hakulab/oxide-code/pull/1605), [#1611](https://github.com/hakulab/oxide-code/pull/1611))
- _(tui)_ Preserve an active tool permission overlay across fullscreen plugin view opens, persist cursor offsets in task-preview drafts and `/resume` search or rename inputs, and eliminate dual-focus states between the composer, side chat, and task strip ([#1612](https://github.com/hakulab/oxide-code/pull/1612), [#1614](https://github.com/hakulab/oxide-code/pull/1614))

### Dependencies

- _(deps)_ Update `walkdir` to `3` ([#1589](https://github.com/hakulab/oxide-code/pull/1589))

[0.2.0-alpha.5]: https://github.com/hakulab/oxide-code/compare/v0.2.0-alpha.4...v0.2.0-alpha.5

## [0.2.0-alpha.4] - 2026-12-15

### Highlights

- Cross-process peer discovery and Unix-socket IPC (`ox sessions live`, `/peers`, and `session:<id>` routing) let concurrent `ox` sessions find and message one another, while a unified permission gate now spans `Agent` and plugin tool calls with post-`PreToolUse` display and a binary `[y] Allow` / `[n] Deny` prompt.
- Plugin reliability and ergonomics advance with automatic crash recovery, `/plugin reload`, protocol capability negotiation, the offline `ox plugin test` conformance harness, and canonical `/<plugin>:<name>` slash commands with 6-tier completion ranking and `Enter`-to-execute.
- Compaction gains configurable safety modes (`auto`, `confirm`, and `manual`), an auto-compaction loop guard, and `<subagent-outputs>` preservation, paired with CJK-aware token estimation and the `/context` breakdown overlay with prompt-cache hit ratios.
- Operational diagnostics expand with the offline read-only `ox doctor` subcommand (`--json`), severity-tiered `tracing` hook logs in `ox.log`, and JSON `auth_command` provider credentials with TTL caching and HTTP 401 refresh.

### Added

- _(core)_ Add cross-process peer session discovery and same-UID Unix-socket IPC (`$XDG_RUNTIME_DIR/ox/peers` with `$XDG_STATE_HOME/ox/peers` fallback), `session:<id>` message routing across TUI and headless runs, the `/peers` TUI command, and `ox sessions live [--json]` ([#1539](https://github.com/hakulab/oxide-code/pull/1539))
- _(core)_ Enforce a unified permission gate across `Agent`, subagents, and plugin `host/invoke_tool` / `host/ask_permission` callbacks, running `PreToolUse` hooks before display extraction and permission evaluation with a binary `[y] Allow` / `[n] Deny` TUI approval overlay ([#1533](https://github.com/hakulab/oxide-code/pull/1533), [#1543](https://github.com/hakulab/oxide-code/pull/1543))
- _(plugins)_ Add automatic crash recovery with exponential backoff (`1s`, `2s`, `4s`, up to 3 attempts) to `PluginClient`, along with the `/plugin reload` built-in TUI command for in-place workspace plugin reloading ([#1541](https://github.com/hakulab/oxide-code/pull/1541))
- _(compaction)_ Add `[compaction].mode` (`auto`, `confirm`, `manual`) with an interactive TUI confirmation overlay, `[compaction].compact_prompt_append`, a 3-turn auto-compaction loop guard, and `<subagent-outputs>` preservation across compaction ([#1536](https://github.com/hakulab/oxide-code/pull/1536))
- _(cli)_ Add the offline read-only `ox doctor` diagnostics subcommand (`--json`) covering environment, configuration, models, instructions, skills, prompts, plugins, hooks, SQLite storage, and TLS / proxy settings, alongside severity-tiered structured `tracing` hook logs in `ox.log` ([#1535](https://github.com/hakulab/oxide-code/pull/1535), [#1554](https://github.com/hakulab/oxide-code/pull/1554))
- _(protocol)_ Add protocol version and capability negotiation to plugin initialization, a v1 golden JSON Schema diff gate in `ox-protocol`, and the offline `ox plugin test` conformance harness (`--json`) ([#1537](https://github.com/hakulab/oxide-code/pull/1537))
- _(core)_ Add CJK, Hangul, Kana, and fullwidth-aware token estimation, the `/context` token breakdown overlay with auto-compaction headroom, and session prompt-cache hit ratios in `/context` and `/stats` ([#1532](https://github.com/hakulab/oxide-code/pull/1532))
- _(client)_ Support JSON `auth_command` credentials (`token`, `headers`, and `expires_at`) with 60-second early-refresh TTL caching, single-flight deduplication, and single-retry HTTP 401 refresh across OpenAI, Anthropic, and Google wires ([#1531](https://github.com/hakulab/oxide-code/pull/1531))
- _(protocol)_ Forward optional `session_id` and `agent_id` caller metadata in plugin `tool/call` requests across root agents, nested subagents, and persistent team peers ([#1530](https://github.com/hakulab/oxide-code/pull/1530))

### Changed

- _(tui)_ Register plugin slash commands canonically under `/<plugin>:<name>`, rank `/` completion and `/palette` matches across 6 tiers against both full names and command suffixes, execute highlighted `/` popup items on `Enter` (`Tab` inserts with a trailing space), and dispatch unique bare `/<name>` suffixes directly ([#1534](https://github.com/hakulab/oxide-code/pull/1534), [#1549](https://github.com/hakulab/oxide-code/pull/1549))
- _(nix)_ Pin the `agent-memory` flake input to `v0.1.0-alpha.1` and drop `follows` overrides so Nix builds consume cached `agent-memory` binaries from `cache.hakula.xyz` ([#1556](https://github.com/hakulab/oxide-code/pull/1556))

### Fixed

- _(tui)_ Estimate pre-turn `/stats` `Context` tab shares cleanly, size `Overlay::Info` dynamically from viewport height with overflow scroll indicators, add `/resume` split-divider padding, order `KeyChord` modifiers consistently (`Ctrl+` → `Alt+` → `Cmd+` → `Shift+`), and remove redundant `"Side: Side chat"` headers ([#1538](https://github.com/hakulab/oxide-code/pull/1538))
- _(core)_ Treat closed transports and broken pipes during plugin `shutdown` RPCs as success after reaping the child process ([#1542](https://github.com/hakulab/oxide-code/pull/1542))

[0.2.0-alpha.4]: https://github.com/hakulab/oxide-code/compare/v0.2.0-alpha.3...v0.2.0-alpha.4

## [0.2.0-alpha.3] - 2026-12-14

### Highlights

- Concurrent `/side` chat pane (`Alt+S`) and ephemeral `/btw <question>` overlays let you ask read-only side questions or run multi-turn side branches alongside an active main turn, backed by a collapsible `/resume` history tree that previews and forks archived compaction epochs.
- Built-in memory moves out of `ox-core` into the external auto-enabled `ox-plugin-memory` (`hakulab/agent-memory`), joined by the new official `ox-plugin-guard` plugin for declarative prompt and agent hooks, blocking `Stop` and non-blocking `PromptWait` hooks, and interactive permission confirmation overlays.
- Unified `AgentProfile` definitions (`[profiles.<name>]`, `profiles/<name>.toml`, and `profiles/<name>.md`) apply symmetrically across `--profile`, `invoke_subagent`, and `host/complete`, paired with `AgentMailbox` / `TeamHandle` peer messaging and `package_roots` / `AGENTS.md` discovery.
- Bundled official skills debut with `/feedback` across release archives and Nix packages, while `SKILL.md` frontmatter standardizes on kebab-case keys and `ox-plugin-mcp` gains enterprise TLS, proxy controls, file-backed secrets, and dynamic `auth_command` support.
- The built-in model catalog updates to GPT-6.3 Astra and GPT-6.1 Terra with explicit per-model `supported_efforts`, custom `[models.pricing]`, and richer `StatusLineInput` cost, throughput, and active-subagent telemetry.

### Breaking changes

- _(memory)_ Remove the built-in `ox_core::memory` module and `[memory]` configuration table in favor of the external `ox-plugin-memory` plugin from `hakulab/agent-memory`, which auto-enables when installed alongside `ox` or on `PATH` and is bundled in Nix packages and the Home Manager module ([#1512](https://github.com/hakulab/oxide-code/pull/1512), [#1526](https://github.com/hakulab/oxide-code/pull/1526))
- _(models)_ Replace GPT-6.2 Astra with GPT-6.3 Astra, add GPT-6.1 Terra, declare explicit `supported_efforts` for all ten built-in models, and remove the `minimal` reasoning effort level (switch configs, CLI flags, and plugin requests to `low` or another supported level) ([#1502](https://github.com/hakulab/oxide-code/pull/1502))
- _(skills)_ Switch `SKILL.md` frontmatter keys and activation values to canonical kebab-case (`user-invocable`, `on-files`, `on-tools`, and `activation: on-demand`), removing snake_case parsing and unused `model` / `tools` fields ([#1476](https://github.com/hakulab/oxide-code/pull/1476), [#1503](https://github.com/hakulab/oxide-code/pull/1503))
- _(core)_ Unify `[profiles]` and `agents/<name>.md` subagent roles into a single `AgentProfile` schema (`[profiles.<name>]`, `profiles/<name>.toml`, and `profiles/<name>.md`), removing `agents/` discovery, `role` from `invoke_subagent`, and the `--model`-to-profile fallback ([#1468](https://github.com/hakulab/oxide-code/pull/1468), [#1477](https://github.com/hakulab/oxide-code/pull/1477))
- _(hooks)_ Replace singular `matcher` with a `matchers` glob list in hook configs and plugin hook subscriptions ([#1470](https://github.com/hakulab/oxide-code/pull/1470))
- _(core)_ Keep the pre-1.0 SQLite session schema at `user_version = 1` with `idx_sessions_parent_id` folded into initial setup and drop the v1-to-v2 migration path (pre-1.0 databases already at `user_version = 2` must be recreated or downgraded) ([#1505](https://github.com/hakulab/oxide-code/pull/1505))

### Added

- _(tui)_ Add `/btw <question>` ephemeral side questions in a scrollable `Overlay::Info` panel and a concurrent, read-only multi-turn Side Chat pane (`/side [topic | list | close]`, `Alt+S`) with responsive split / drawer layouts, clipboard paste, overlay focus gating, and persisted child-branch history ([#1499](https://github.com/hakulab/oxide-code/pull/1499), [#1518](https://github.com/hakulab/oxide-code/pull/1518), [#1524](https://github.com/hakulab/oxide-code/pull/1524), [#1525](https://github.com/hakulab/oxide-code/pull/1525))
- _(tui)_ Turn `/resume` and `ox sessions list` into a collapsible parent-child history tree with nested archived compaction epochs that can be previewed and forked (`Enter` / `Ctrl+F`) into new active child branches ([#1510](https://github.com/hakulab/oxide-code/pull/1510), [#1516](https://github.com/hakulab/oxide-code/pull/1516))
- _(plugins)_ Add the official `ox-plugin-guard` plugin for declarative TOML prompt hooks (`host/complete`) and multi-turn agent hooks (`host/invoke_tool` → `invoke_subagent`), auto-enabled when `guard.toml` is present ([#1475](https://github.com/hakulab/oxide-code/pull/1475))
- _(hooks)_ Add blocking `Stop` hooks bounded by `max_stop_blocks`, richer `HookInput` context (`session_id`, `last_assistant_message`, `stop_block_count`), non-blocking `PromptWait` hooks for interactive idle and permission waits, and interactive TUI permission confirmation overlays when `PermissionRequest` hooks are configured ([#1470](https://github.com/hakulab/oxide-code/pull/1470), [#1471](https://github.com/hakulab/oxide-code/pull/1471))
- _(skills)_ Add lowest-precedence bundled skill discovery (`XDG_DATA_HOME`, `XDG_DATA_DIRS`, and sibling `skills/`) and ship the official `/feedback` skill in release archives and Nix packages (`programs.oxide-code.defaultSkills.enable`) ([#1519](https://github.com/hakulab/oxide-code/pull/1519), [#1523](https://github.com/hakulab/oxide-code/pull/1523))
- _(core)_ Wire `package_roots` discovery and `AGENTS.md` instruction loading across chat, headless, and ACP runs ([#1467](https://github.com/hakulab/oxide-code/pull/1467))
- _(mcp)_ Add enterprise TLS (`extra_ca_certs`), proxy controls (`no_proxy`, `clear_proxy`), file-backed secrets (`bearer_token_file`, `header_files`, `env_files`), and dynamic `auth_command` support to `ox-plugin-mcp` with credential redaction ([#1466](https://github.com/hakulab/oxide-code/pull/1466))
- _(core)_ Add custom `[models.pricing]` rates and enrich `StatusLineInput` telemetry with `cost_usd`, `output_tokens_per_sec`, `active_subagents`, and `reasoning_effort` ([#1469](https://github.com/hakulab/oxide-code/pull/1469))
- _(core)_ Add cross-provider profile resolution across `--profile`, `invoke_subagent`, and `host/complete`, with orthogonal `SpawnSpec` persistence, streaming spawner, session lineage, `AgentMailbox` / `TeamHandle` persistent peer teammates (`send_message`, `list_peers`), and `host/send_message` / `host/list_peers` plugin callbacks ([#1468](https://github.com/hakulab/oxide-code/pull/1468), [#1477](https://github.com/hakulab/oxide-code/pull/1477), [#1497](https://github.com/hakulab/oxide-code/pull/1497), [#1498](https://github.com/hakulab/oxide-code/pull/1498), [#1517](https://github.com/hakulab/oxide-code/pull/1517))
- _(protocol)_ Forward workspace trust (`trusted`) to plugin `prompt/sections` RPC requests ([#1483](https://github.com/hakulab/oxide-code/pull/1483))

### Changed

- _(core)_ Route always-active skills directly into the `skills` section of `SystemPromptBuilder`, exclude them from the on-demand `load_skill` index, and register non-empty unknown `prompts/<section>.md` files as custom system prompt sections ([#1476](https://github.com/hakulab/oxide-code/pull/1476))
- _(plugin-mcp)_ Migrate `ox-plugin-mcp`'s client transport to the official `rmcp` SDK ([#1450](https://github.com/hakulab/oxide-code/pull/1450))

### Fixed

- _(core)_ Merge `extra_ca_certs` into the default TLS root store so custom CAs extend system roots, and keep the `ox-plugin-statusline` daemon alive on transient Unix-socket `accept()` errors ([#1443](https://github.com/hakulab/oxide-code/pull/1443))

### Dependencies

- _(deps)_ Update `rusqlite` to `0.44` (updating bundled SQLite to `3.55.0`) ([#1520](https://github.com/hakulab/oxide-code/pull/1520))

[0.2.0-alpha.3]: https://github.com/hakulab/oxide-code/compare/v0.2.0-alpha.2...v0.2.0-alpha.3

## [0.2.0-alpha.2] - 2026-12-11

### Highlights

- Bundled official plugins now auto-enable out of the box with `enabled = false` opt-out, joined by two new standalone plugins: `ox-plugin-tools` (`read`, `write`, `edit`, and `bash`) and `ox-plugin-statusline` (shared Unix-socket daemon renderer).
- Interactive `/stats` now opens a 4-tab fullscreen ANSI view (`Overview`, `Models`, `Tools`, and `Context`) with `24h` / `7d` / `30d` / `All` timeframe filters and responsive layouts over the plugin fullscreen shell.
- Rich tool call presentation (`ToolDisplay`) renders unified headers, diff highlighting, theme tokens, omitted-line notices, and structured MCP output across collapsed and expanded views.
- TUI input and session ergonomics gain an atomic recallable steering queue with attachments, layered `Ctrl+C` / `Ctrl+D` exit confirmation, `SIGTERM` / `SIGHUP` / `Ctrl+Z` job control, and `Shift+Insert` clipboard paste.
- `ox` is now Unix-only (Linux and macOS), with hardened atomic writes, `flock`-locked Unix sockets with `peer_cred` UID checks, and shared process-group cleanup across subprocesses.

### Breaking changes

- _(platform)_ Drop Windows support and Windows release archives (`x86_64-pc-windows-msvc` `.zip`), publishing `.tar.gz` archives for Linux (`x86_64-unknown-linux-gnu`) and macOS (`aarch64-apple-darwin`) only ([#1296](https://github.com/hakulab/oxide-code/pull/1296))
- _(tools)_ Move `read`, `write`, `edit`, and `bash` out of `ox-core` into the auto-enabled `ox-plugin-tools` plugin, and require an `edits` array (`{ old_text, new_text, replace_all? }`) for `edit` tool calls (removing top-level `old_text`, `new_text`, and `replace_all` fields) ([#1367](https://github.com/hakulab/oxide-code/pull/1367), [#1373](https://github.com/hakulab/oxide-code/pull/1373), [#1375](https://github.com/hakulab/oxide-code/pull/1375))
- _(tui)_ Replace `tui.chrome.message_style` and `tui.glyphs.accent_bar` with per-role `[tui.chrome.prefixes]` (`user`, `thinking`, `assistant`, `system`), and remove `Density::Relaxed`, the `compact` preset, `InputBorderStyle::Plain`, `ToolStyle::Card`, `chrome.transcript_border`, `chrome.show_dividers`, `layout.padding_x`, and `input.padding_x` ([#1320](https://github.com/hakulab/oxide-code/pull/1320), [#1323](https://github.com/hakulab/oxide-code/pull/1323), [#1378](https://github.com/hakulab/oxide-code/pull/1378))
- _(tui)_ Remove Claude Code compatibility fields (`workspace`, `context_window`) from the external statusline JSON input schema, keeping only `ox`'s native `cwd`, `model`, `context`, and `status` fields ([#1272](https://github.com/hakulab/oxide-code/pull/1272))
- _(core)_ Collapse `state.db` to a single schema v1 with telemetry columns (`reasoning_tokens`, `ttft_ms`, `is_error`, and `tool_events`) without v1-to-v2 migration, and remove undocumented `"none"` reasoning effort and `".."` compaction range aliases ([#1274](https://github.com/hakulab/oxide-code/pull/1274), [#1382](https://github.com/hakulab/oxide-code/pull/1382), [#1406](https://github.com/hakulab/oxide-code/pull/1406))

### Added

- _(plugins)_ Add `ox-plugin-tools` (`read`, `write`, `edit`, `bash`) with `read` continuation hints, `edit` fuzzy / CRLF / atomic batch edits, and `bash` process-group cleanup, spill files, and signal reporting ([#1347](https://github.com/hakulab/oxide-code/pull/1347), [#1348](https://github.com/hakulab/oxide-code/pull/1348), [#1367](https://github.com/hakulab/oxide-code/pull/1367))
- _(plugins)_ Add standalone `ox-plugin-statusline` with shared Unix-socket daemon mode and priority-based segment hiding, and auto-enable bundled official plugins (`tools`, `compaction`, `stats`, `statusline`, and conditionally `mcp`) with `enabled = false` opt-out ([#1287](https://github.com/hakulab/oxide-code/pull/1287), [#1289](https://github.com/hakulab/oxide-code/pull/1289), [#1293](https://github.com/hakulab/oxide-code/pull/1293), [#1308](https://github.com/hakulab/oxide-code/pull/1308))
- _(stats)_ Add an interactive 4-tab fullscreen `/stats` view (`Overview`, `Models`, `Tools`, `Context`) with activity heatmap, timeframe filters (`24h`, `7d`, `30d`, `All`), and responsive ANSI rendering over the plugin fullscreen shell ([#1382](https://github.com/hakulab/oxide-code/pull/1382), [#1388](https://github.com/hakulab/oxide-code/pull/1388), [#1389](https://github.com/hakulab/oxide-code/pull/1389), [#1416](https://github.com/hakulab/oxide-code/pull/1416))
- _(tui)_ Add `ToolDisplay` presentation blocks with diff highlighting, theme tokens, omitted-line notices, structured MCP display, and unified header / argument summarization ([#1355](https://github.com/hakulab/oxide-code/pull/1355), [#1358](https://github.com/hakulab/oxide-code/pull/1358), [#1399](https://github.com/hakulab/oxide-code/pull/1399), [#1401](https://github.com/hakulab/oxide-code/pull/1401), [#1431](https://github.com/hakulab/oxide-code/pull/1431))
- _(tui)_ Add an atomic recallable steering queue with attachment support and a dedicated queue UI strip ([#1369](https://github.com/hakulab/oxide-code/pull/1369))
- _(tui)_ Add layered `Ctrl+C` / `Ctrl+D` exit confirmation and turn interruption (with a 2-second quit confirmation window and separate `quit`, `interrupt`, and `delete-or-eof` actions), `SIGTERM` / `SIGHUP` / `Ctrl+Z` job control handling, and `Shift+Insert` clipboard paste ([#1319](https://github.com/hakulab/oxide-code/pull/1319), [#1356](https://github.com/hakulab/oxide-code/pull/1356), [#1368](https://github.com/hakulab/oxide-code/pull/1368), [#1370](https://github.com/hakulab/oxide-code/pull/1370), [#1384](https://github.com/hakulab/oxide-code/pull/1384))
- _(core)_ Make the plugin transport full-duplex with `$/cancelRequest` cancellation, per-call `cwd` forwarding, unbounded RPC timeout support (`timeout_ms = 0`), and shared Unix process-group cleanup across non-interactive subprocesses ([#1361](https://github.com/hakulab/oxide-code/pull/1361), [#1362](https://github.com/hakulab/oxide-code/pull/1362), [#1363](https://github.com/hakulab/oxide-code/pull/1363))
- _(core)_ Harden file and socket security with atomic writes, private permissions, inode tracking, non-blocking opens, `flock` socket locking, and `peer_cred` UID verification ([#1353](https://github.com/hakulab/oxide-code/pull/1353), [#1354](https://github.com/hakulab/oxide-code/pull/1354))
- _(core)_ Support YAML block scalars and sequences in `SKILL.md` frontmatter ([#1364](https://github.com/hakulab/oxide-code/pull/1364))
- _(nix)_ Install bundled official plugins alongside `ox` by default in Nix packages and the Home Manager module ([#1286](https://github.com/hakulab/oxide-code/pull/1286))

### Changed

- _(compaction)_ Delegate conversation compaction exclusively to `ox-plugin-compaction` and remove the duplicate built-in compaction engine from `ox-core` ([#1294](https://github.com/hakulab/oxide-code/pull/1294))
- _(tui)_ Delegate statusline rendering to `ox-plugin-statusline` and `/stats` to `ox-plugin-stats`, removing the duplicate built-in renderers from `ox-tui` ([#1293](https://github.com/hakulab/oxide-code/pull/1293), [#1307](https://github.com/hakulab/oxide-code/pull/1307))
- _(tui)_ Hide lower-priority statusline segments cleanly on narrow terminals with configurable per-segment `priority`, truncating only the last remaining segment ([#1308](https://github.com/hakulab/oxide-code/pull/1308))

### Fixed

- _(runtime)_ Wire `host/complete` callbacks for workspace plugins across TUI, ACP, and headless runs, and fix cancel-unsafe line reading in `ox-acp` when `session/cancel` or `shutdown` arrives mid-stream ([#1300](https://github.com/hakulab/oxide-code/pull/1300))
- _(core)_ Preserve the real tail of large `bash` `stderr` output beyond 64 KiB, avoid dangling newlines when truncating multi-byte UTF-8 memory snippets, and skip unregistered `.md` files in prompt override directories ([#1301](https://github.com/hakulab/oxide-code/pull/1301))
- _(tui)_ Synchronize transcript rewind indices and hit-mapping when injected `!cmd` shell outputs sit between user turns ([#1307](https://github.com/hakulab/oxide-code/pull/1307))
- _(tui)_ Inherit default `status_separator` in the `nerd` preset, gate Nerd Font PUA statusline caps and chevrons on the `nerd` preset, and align expanded tool call gutter rails directly under the status icon ([#1268](https://github.com/hakulab/oxide-code/pull/1268), [#1321](https://github.com/hakulab/oxide-code/pull/1321), [#1371](https://github.com/hakulab/oxide-code/pull/1371))

### Dependencies

- _(deps)_ Update `serde_json` to address `RUSTSEC-2026-0650` ([#1279](https://github.com/hakulab/oxide-code/pull/1279))

[0.2.0-alpha.2]: https://github.com/hakulab/oxide-code/compare/v0.2.0-alpha.1...v0.2.0-alpha.2

## [0.2.0-alpha.1] - 2026-12-08

### Highlights

- Clean-slate v0.2 architecture built around a minimal, TUI-free Rust core (`ox-core`) with built-in tools, multi-turn agent loops, subagent spawning, and SQLite session persistence.
- Native streaming clients for Google Gemini, OpenAI Responses, and Anthropic Messages with reasoning effort, cache accounting, and multimodal attachments.
- Composable terminal UI (`ox-tui`) with incremental Markdown, TOML themes, orthogonal layout / glyph presets, configurable statuslines, fullscreen session pickers, and transcript rewind.
- Process-isolated stdio JSON-RPC 2.0 plugin host alongside three official plugins (`ox-plugin-compaction`, `ox-plugin-mcp`, and `ox-plugin-stats`) and deterministic `SKILL.md` skills.
- Native Agent Client Protocol stdio server (`ox-acp`, `ox acp`) and Nix flake packages, overlay, and `programs.oxide-code` Home Manager module.

### Breaking changes

- `v0.2.0-alpha.1` is a clean-slate architectural rewrite from v0.1 (v0.1 is archived at [hakulattic/oxide-code-v0.1](https://github.com/hakulattic/oxide-code-v0.1)).
- Layered TOML configuration (`config.toml`, `config.d/*.toml`, per-kind drop-in files, and `models.toml` overrides) replaces the v0.1 configuration layout.
- A new SQLite session schema and out-of-process JSON-RPC 2.0 plugins replace the v0.1 session database, internal extension points, and built-in subsystem wiring.

### Added

- _(core)_ Minimal, TUI-free Rust core (`ox-core`) and agent runtime:

  - Workspace crates, core message types, `ProviderConfig`, and one-shot completion (`ox complete`) ([#919](https://github.com/hakulab/oxide-code/pull/919))
  - Built-in file, search, and shell tools with `FileTracker` ([#927](https://github.com/hakulab/oxide-code/pull/927))
  - Multi-turn agent loop and `ox run` subcommand ([#934](https://github.com/hakulab/oxide-code/pull/934))
  - Unified subagent spawning (`invoke_subagent`) with configurable depth caps and narrowing tool allowlists ([#983](https://github.com/hakulab/oxide-code/pull/983))
  - Project root trust store for hooks and commands, plus per-project memory directories ([#986](https://github.com/hakulab/oxide-code/pull/986), [#987](https://github.com/hakulab/oxide-code/pull/987))

- _(client)_ Native streaming wires and provider transport:

  - Google Gemini, OpenAI Responses, and Anthropic Messages streaming wires with credential precedence and SSE bounds hardening ([#919](https://github.com/hakulab/oxide-code/pull/919), [#926](https://github.com/hakulab/oxide-code/pull/926), [#928](https://github.com/hakulab/oxide-code/pull/928), [#930](https://github.com/hakulab/oxide-code/pull/930))
  - Reasoning effort, redacted reasoning replay, and prompt cache accounting ([#936](https://github.com/hakulab/oxide-code/pull/936))
  - Per-provider retries, request timeouts, `extra_ca_certs` TLS verification, and multimodal attachment serialization ([#923](https://github.com/hakulab/oxide-code/pull/923), [#975](https://github.com/hakulab/oxide-code/pull/975), [#1047](https://github.com/hakulab/oxide-code/pull/1047))

- _(config)_ Layered declarative TOML configuration and model catalog:

  - XDG default config auto-discovery, `config.d/*.toml` and per-kind drop-in files, CLI overrides, and shareable `package_roots` ([#957](https://github.com/hakulab/oxide-code/pull/957), [#1002](https://github.com/hakulab/oxide-code/pull/1002))
  - Built-in model catalog with named tier profiles, layered `models.toml` overrides, and `reasoning_effort` clamping ([#980](https://github.com/hakulab/oxide-code/pull/980), [#1000](https://github.com/hakulab/oxide-code/pull/1000))

- _(session)_ SQLite session storage, steering, and compaction:

  - SQLite session persistence integrated into `ox run` with `ox sessions` and `ox sessions show` ([#935](https://github.com/hakulab/oxide-code/pull/935), [#945](https://github.com/hakulab/oxide-code/pull/945), [#1233](https://github.com/hakulab/oxide-code/pull/1233))
  - Session fork, collapse, and rewind with mid-stream steering queues and cancellation interrupts ([#1025](https://github.com/hakulab/oxide-code/pull/1025), [#1048](https://github.com/hakulab/oxide-code/pull/1048), [#1053](https://github.com/hakulab/oxide-code/pull/1053))
  - Multimodal attachment types, model modalities, and persisted attachment blob hydration across switch, fork, and rewind ([#1043](https://github.com/hakulab/oxide-code/pull/1043), [#1235](https://github.com/hakulab/oxide-code/pull/1235))
  - Conversation compaction engine, `/compact` command, compaction epoch APIs, and post-compaction rewind / fork history sync ([#1089](https://github.com/hakulab/oxide-code/pull/1089), [#1091](https://github.com/hakulab/oxide-code/pull/1091), [#1095](https://github.com/hakulab/oxide-code/pull/1095), [#1233](https://github.com/hakulab/oxide-code/pull/1233))

- _(tui)_ Interactive terminal UI (`ox-tui`), themes, and statusline chrome:

  - Core interactive UI, overlay primitives, keymap, custom keybindings, multi-key chords (`Esc Esc`, `Ctrl+X Ctrl+E`), dynamic `/help`, and command palette ([#946](https://github.com/hakulab/oxide-code/pull/946), [#958](https://github.com/hakulab/oxide-code/pull/958), [#1044](https://github.com/hakulab/oxide-code/pull/1044), [#1090](https://github.com/hakulab/oxide-code/pull/1090))
  - Incremental Markdown rendering, GFM tables, highlighted fenced code blocks with fence chrome, collapsible thinking blocks (`Ctrl+O`), synchronized output, streaming redraw coalescing, and trailing-block caching ([#966](https://github.com/hakulab/oxide-code/pull/966), [#1018](https://github.com/hakulab/oxide-code/pull/1018), [#1170](https://github.com/hakulab/oxide-code/pull/1170), [#1175](https://github.com/hakulab/oxide-code/pull/1175), [#1178](https://github.com/hakulab/oxide-code/pull/1178), [#1240](https://github.com/hakulab/oxide-code/pull/1240))
  - Fullscreen searchable `/resume` session picker, fullscreen transcript rewind, steering interrupt, unified select search bar, and Markdown confirmation prompts ([#1050](https://github.com/hakulab/oxide-code/pull/1050), [#1138](https://github.com/hakulab/oxide-code/pull/1138), [#1142](https://github.com/hakulab/oxide-code/pull/1142), [#1169](https://github.com/hakulab/oxide-code/pull/1169))
  - Slash command registry, extensible aliases, `/export`, `/copy` and `/copy code` via OSC 52, `!` shell prefix, and `Ctrl+L` visual clear ([#965](https://github.com/hakulab/oxide-code/pull/965), [#988](https://github.com/hakulab/oxide-code/pull/988), [#1077](https://github.com/hakulab/oxide-code/pull/1077), [#1080](https://github.com/hakulab/oxide-code/pull/1080), [#1092](https://github.com/hakulab/oxide-code/pull/1092))
  - Readline editing, `Up` / `Down` prompt history, reverse search, external editor, undo / redo, bracketed paste with long-paste folding chips, and SSH-aware clipboard paste (`ox clip-serve`) ([#1020](https://github.com/hakulab/oxide-code/pull/1020), [#1069](https://github.com/hakulab/oxide-code/pull/1069), [#1177](https://github.com/hakulab/oxide-code/pull/1177), [#1179](https://github.com/hakulab/oxide-code/pull/1179))
  - Mouse wheel scrolling, viewport-scaled `PageUp` / `PageDown`, mouse clicks across overlays / pickers / transcript, inline links, subagent status strip, and contextual rate-limited hints ([#1024](https://github.com/hakulab/oxide-code/pull/1024), [#1084](https://github.com/hakulab/oxide-code/pull/1084), [#1118](https://github.com/hakulab/oxide-code/pull/1118), [#1188](https://github.com/hakulab/oxide-code/pull/1188), [#1206](https://github.com/hakulab/oxide-code/pull/1206))
  - Composable TOML themes (`catppuccin-mocha` default, `material-dark`, and additional palettes), configurable layout, and orthogonal layout / glyph presets (`default`, `nerd`, `ascii`, `compact`) ([#966](https://github.com/hakulab/oxide-code/pull/966), [#1009](https://github.com/hakulab/oxide-code/pull/1009), [#1013](https://github.com/hakulab/oxide-code/pull/1013), [#1038](https://github.com/hakulab/oxide-code/pull/1038), [#1172](https://github.com/hakulab/oxide-code/pull/1172), [#1212](https://github.com/hakulab/oxide-code/pull/1212))
  - Configurable statusline styles (`pill`, `plain`, `powerline`) with per-segment colors, async external command segments, and Claude Code statusline schema support ([#977](https://github.com/hakulab/oxide-code/pull/977), [#1022](https://github.com/hakulab/oxide-code/pull/1022), [#1083](https://github.com/hakulab/oxide-code/pull/1083), [#1105](https://github.com/hakulab/oxide-code/pull/1105), [#1168](https://github.com/hakulab/oxide-code/pull/1168), [#1215](https://github.com/hakulab/oxide-code/pull/1215), [#1230](https://github.com/hakulab/oxide-code/pull/1230))
  - Animated Braille activity indicator (`chrome.activity_indicator`), running tool / subagent spinners, and configurable spinner frame arrays ([#1181](https://github.com/hakulab/oxide-code/pull/1181), [#1207](https://github.com/hakulab/oxide-code/pull/1207), [#1228](https://github.com/hakulab/oxide-code/pull/1228), [#1245](https://github.com/hakulab/oxide-code/pull/1245), [#1251](https://github.com/hakulab/oxide-code/pull/1251))

- _(extensions)_ Plugin host, hooks, prompt sections, and permission gate:

  - Long-lived stdio JSON-RPC 2.0 plugin host for tools, slash commands, hooks, prompt sections, hints, attachment converters, and host callbacks ([#956](https://github.com/hakulab/oxide-code/pull/956), [#972](https://github.com/hakulab/oxide-code/pull/972), [#1019](https://github.com/hakulab/oxide-code/pull/1019), [#1023](https://github.com/hakulab/oxide-code/pull/1023), [#1051](https://github.com/hakulab/oxide-code/pull/1051), [#1107](https://github.com/hakulab/oxide-code/pull/1107))
  - Out-of-process command hooks with lifecycle events, glob matchers, context injection, and customizable `allow` / `deny` / `ask` permission gates ([#944](https://github.com/hakulab/oxide-code/pull/944), [#974](https://github.com/hakulab/oxide-code/pull/974), [#1003](https://github.com/hakulab/oxide-code/pull/1003))
  - Named system prompt sections, placeholder engine, and fair water-filling token budgets ([#976](https://github.com/hakulab/oxide-code/pull/976), [#1120](https://github.com/hakulab/oxide-code/pull/1120))

- _(plugins)_ Official out-of-process plugins:

  - `ox-plugin-mcp`: stdio and HTTP MCP bridge with Unix socket sharing, `ox mcp` CLI, deferred and configurable eager tool schema loading, stdin `BrokenPipe` handling, and Windows build support ([#959](https://github.com/hakulab/oxide-code/pull/959), [#967](https://github.com/hakulab/oxide-code/pull/967), [#1123](https://github.com/hakulab/oxide-code/pull/1123), [#1139](https://github.com/hakulab/oxide-code/pull/1139), [#1159](https://github.com/hakulab/oxide-code/pull/1159), [#1239](https://github.com/hakulab/oxide-code/pull/1239))
  - `ox-plugin-compaction` and `ox-plugin-stats`: reference compaction plugin and `/stats` usage reporting backed by SQLite `StateStore` ([#1078](https://github.com/hakulab/oxide-code/pull/1078), [#1122](https://github.com/hakulab/oxide-code/pull/1122))

- _(skills)_ Deterministic `SKILL.md` discovery with `load_skill`, always-active and matcher-triggered auto-loading, and user-invocable skill slash commands ([#970](https://github.com/hakulab/oxide-code/pull/970), [#981](https://github.com/hakulab/oxide-code/pull/981), [#989](https://github.com/hakulab/oxide-code/pull/989))

- _(acp)_ Native Agent Client Protocol stdio server (`ox-acp`, `ox acp`) with multimodal attachment support and zero TUI dependency ([#982](https://github.com/hakulab/oxide-code/pull/982), [#1086](https://github.com/hakulab/oxide-code/pull/1086))

- _(cli)_ Shared attachment loader (`ox run --attach`) and rotating file logging with piped plugin stderr ([#1071](https://github.com/hakulab/oxide-code/pull/1071), [#1176](https://github.com/hakulab/oxide-code/pull/1176))

- _(nix)_ Nix flake packages (`ox`, `ox-plugin-compaction`, `ox-plugin-mcp`, `ox-plugin-stats`), overlay, and `programs.oxide-code` Home Manager module ([#971](https://github.com/hakulab/oxide-code/pull/971), [#973](https://github.com/hakulab/oxide-code/pull/973), [#1218](https://github.com/hakulab/oxide-code/pull/1218))

[0.2.0-alpha.1]: https://github.com/hakulab/oxide-code/releases/tag/v0.2.0-alpha.1

## [0.1.0-alpha.13] - 2026-11-25

### Highlights

- Permission path globs now exclude `/` from bracket character classes and support POSIX classes such as `[[:digit:]]` and `[[:upper:]]`.
- TUI modals ignore stray modified keys, `/help` lists `Ctrl+R`, and `Ctrl+Home` / `Ctrl+End` scroll the chat view reliably.

### Fixed

- _(permission)_ Adopt `globset` 0.4.22 bracket and POSIX character class semantics in path globs: bracket classes exclude `/` when matching path segments, POSIX classes such as `[[:digit:]]` and `[[:upper:]]` work, and case-folded deny and ask globs match case-sensitive POSIX classes ([#889](https://github.com/hakulab/oxide-code/pull/889))
- _(tui)_ Guard buffered and modified keys in delete-confirmation and question modals so stray chords do not trigger actions or jump into the freeform editor, list `Ctrl+R` in `/help`, and match `Ctrl+Home` / `Ctrl+End` chords in input forwarding and chat scrolling ([#894](https://github.com/hakulab/oxide-code/pull/894))
- _(docs)_ Align user guides and design documentation with current behavior, adding the question-modal guide and missing status-line segment entries in theming docs ([#891](https://github.com/hakulab/oxide-code/pull/891))

[0.1.0-alpha.13]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.12...v0.1.0-alpha.13

## [0.1.0-alpha.12] - 2026-11-18

### Highlights

- The Nix overlay and Home Manager now build `ox` for static, musl, and cross targets.
- The Homebrew formula has moved to the shared tap.

### Fixed

- _(nix)_ Build `ox` with the consumer's package set for static, musl, and cross targets. Matching native platforms still reuse the flake package. When the builder cannot execute the target binary, installation skips the version check and Home Manager disables configuration validation by default ([#874](https://github.com/hakulab/oxide-code/pull/874))

### Changed

- _(homebrew)_ Install the formula from the shared tap with `brew install hakula139/tap/oxide-code` and update it with `brew upgrade hakula139/tap/oxide-code` ([#870](https://github.com/hakulab/oxide-code/pull/870))

[0.1.0-alpha.12]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.11...v0.1.0-alpha.12

## [0.1.0-alpha.11] - 2026-11-15

### Highlights

- `auto` is now the default permission mode: unmatched actions are classified to run or request approval.
- Agents can ask questions inline, and users can configure timeouts for question and approval waits.
- Interactive sessions use the TUI, while `-p` handles one-shot and piped prompts.

### Breaking changes

- _(permission)_ Make `auto` the default mode, using a configurable model to allow unmatched actions or request approval. Explicit deny and ask rules, read-only plan mode, and session grants take precedence, and classifier failures request approval. Use `permission.auto.model` and `permission.auto.instructions` to configure classification. Set `permission.mode = "manual"` to keep manual approval, and replace removed `permission.defaults` entries and implicit read or workspace-edit approvals with explicit rules ([#833](https://github.com/hakulab/oxide-code/pull/833))
- _(permission)_ Scope read and edit path rules to native file tools and search walks. Bash now uses explicit exec rules and the selected permission mode without inferred filesystem effects. Configure explicit exec rules for fixed command policies, or use automatic classification and manual approval ([#835](https://github.com/hakulab/oxide-code/pull/835))
- Remove the bare `--no-tui` REPL. Interactive sessions require a terminal on stdin and stdout, while `-p` retains one-shot prompts, piped input, continued sessions, and structured output ([#838](https://github.com/hakulab/oxide-code/pull/838))

### Added

- _(tool)_ Let the agent ask a question and continue the turn with the answer. The TUI offers recommended choices, freeform input, skip, and cancel, and restores the selected answer or editor when a collapsed prompt becomes visible ([#834](https://github.com/hakulab/oxide-code/pull/834), [#865](https://github.com/hakulab/oxide-code/pull/865))
- _(interaction)_ Configure optional question and approval waits with `timeout_seconds` and `on_timeout` under `[interaction.questions]` and `[interaction.approvals]`. Questions use the recommended choice or skip on timeout, while approvals deny by default or allow when explicitly configured ([#839](https://github.com/hakulab/oxide-code/pull/839))

### Fixed

- _(driver)_ Preserve inherited ignored signals, so ignored terminal hangups and interrupts continue to be ignored when sessions start under `nohup` or shells that set those dispositions ([#828](https://github.com/hakulab/oxide-code/pull/828))
- _(prompt)_ Describe `auto` and `manual` behavior accurately in the System prompt, without claiming the wrong default, workspace-edit permission, or automatic approval for unanalyzable syntax ([#854](https://github.com/hakulab/oxide-code/pull/854))
- _(release)_ Preserve existing Homebrew formula branch edits and recover a missing pull request when a workflow rerun follows a successful push ([#864](https://github.com/hakulab/oxide-code/pull/864))

[0.1.0-alpha.11]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.10...v0.1.0-alpha.11

## [0.1.0-alpha.10] - 2026-11-01

### Highlights

- Search earlier prompts with Ctrl+R and recall them into the draft.
- Sessions now use SQLite, with forks when concurrent processes write the same session.
- Nix consumers reuse upstream packages, with release closures retained in Cachix.

### Breaking changes

- _(session)_ Sessions now live in `$XDG_DATA_HOME/ox/sessions.db`. Existing alpha.9-and-earlier session files are not loaded or migrated. `ox export` and `ox -r <file>` exchange the new format ([#686](https://github.com/hakulab/oxide-code/pull/686), [#714](https://github.com/hakulab/oxide-code/pull/714), [#729](https://github.com/hakulab/oxide-code/pull/729))
- _(config)_ Replace `client.api_key` with `[client.auth] type = "api-key"`. Credentials and custom headers validate at startup. Configured CA bundle paths must be absolute or begin with `~/` ([#689](https://github.com/hakulab/oxide-code/pull/689), [#693](https://github.com/hakulab/oxide-code/pull/693))
- _(theme)_ Custom theme files must add five `effort_*` slots plus `diff_add_word` and `diff_del_word`. Bare colors on background slots now set their background ([#691](https://github.com/hakulab/oxide-code/pull/691), [#775](https://github.com/hakulab/oxide-code/pull/775))
- _(tool)_ Existing files are rewritten in place on Linux, preserving their inode, metadata and hard links. A crash, full disk or interrupted write can leave a partial file, and readers can see the rewrite ([#694](https://github.com/hakulab/oxide-code/pull/694), [#747](https://github.com/hakulab/oxide-code/pull/747))
- _(headless)_ `stream-json` diff results replace `data.chunk` with `data.hunks`, including context and optional changed-word byte ranges. Capped diffs report `omitted_lines` ([#775](https://github.com/hakulab/oxide-code/pull/775))
- _(nix)_ The `flake-utils` input is removed. Package builds use nixpkgs' Rust, and `nix flake check` runs the tests separately. Keep oxide-code's own nixpkgs input to reuse its published package ([#733](https://github.com/hakulab/oxide-code/pull/733), [#806](https://github.com/hakulab/oxide-code/pull/806))

### Security

- _(config)_ Reject credentials embedded in an API base URL and redact them from validation errors. Such URLs could expose passwords in diagnostics and send an unintended Basic authorization header. Affected: v0.1.0-alpha.1 through v0.1.0-alpha.9 ([#674](https://github.com/hakulab/oxide-code/pull/674))
- _(permission)_ Enforce file rules for literal reader targets, paths after directory changes, `sed` reads and writes, shell scripts and startup files, read-write redirections, `$PWD` and Unix `~user` paths. Earlier shell analysis could miss these accesses or offer approval for a denied read. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.9 ([#754](https://github.com/hakulab/oxide-code/pull/754), [#768](https://github.com/hakulab/oxide-code/pull/768), [#771](https://github.com/hakulab/oxide-code/pull/771), [#780](https://github.com/hakulab/oxide-code/pull/780))

### Added

- Search retained prompts with Ctrl+R, switch project scope with Ctrl+S, and recall a result without sending it ([#794](https://github.com/hakulab/oxide-code/pull/794))
- Show surrounding lines and changed words in file-edit previews, including breaks between distant hunks ([#775](https://github.com/hakulab/oxide-code/pull/775))

### Fixed

- _(tool)_ Resolve file targets and approval paths consistently, preserve untouched line endings, retain partial-read limits after edits, and create files on volumes such as exFAT ([#676](https://github.com/hakulab/oxide-code/pull/676), [#686](https://github.com/hakulab/oxide-code/pull/686), [#694](https://github.com/hakulab/oxide-code/pull/694), [#730](https://github.com/hakulab/oxide-code/pull/730), [#778](https://github.com/hakulab/oxide-code/pull/778), [#783](https://github.com/hakulab/oxide-code/pull/783))
- _(tool)_ Reject malformed or unknown tool-input fields before requesting approval ([#744](https://github.com/hakulab/oxide-code/pull/744))
- _(permission)_ Apply protected-name rules to descendants and POSIX, drive and UNC roots, and give configured ask rules consistent priority. Possible recursive reads ask outside yolo without making yolo deny the whole search ([#754](https://github.com/hakulab/oxide-code/pull/754), [#793](https://github.com/hakulab/oxide-code/pull/793))
- _(session)_ Keep manual titles and the original persistence error, and save tool rounds in the order needed to resume them ([#680](https://github.com/hakulab/oxide-code/pull/680), [#681](https://github.com/hakulab/oxide-code/pull/681), [#755](https://github.com/hakulab/oxide-code/pull/755))
- _(tui)_ Preserve unsent and queued prompts through failed sign-in, compaction and session switches, and resume the queue after completed operations ([#680](https://github.com/hakulab/oxide-code/pull/680), [#725](https://github.com/hakulab/oxide-code/pull/725), [#728](https://github.com/hakulab/oxide-code/pull/728), [#738](https://github.com/hakulab/oxide-code/pull/738))
- _(tui)_ Keep deletion confirmation usable when an operation is busy and edit whole grapheme clusters with readline keys ([#712](https://github.com/hakulab/oxide-code/pull/712), [#723](https://github.com/hakulab/oxide-code/pull/723))
- _(tui)_ Reach Plan before Yolo in the mode cycle, refresh pull requests after checkout, and bound `/diff` reads ([#690](https://github.com/hakulab/oxide-code/pull/690), [#692](https://github.com/hakulab/oxide-code/pull/692))
- _(driver)_ Replace invalid stdin bytes, preserve signal termination, stop when stdout closes, and fail runs whose sessions cannot be saved ([#675](https://github.com/hakulab/oxide-code/pull/675), [#678](https://github.com/hakulab/oxide-code/pull/678))
- _(bash)_ Preserve arriving stdout/stderr order and keep killed commands from breaking Git Bash on Windows ([#710](https://github.com/hakulab/oxide-code/pull/710), [#739](https://github.com/hakulab/oxide-code/pull/739))
- _(config)_ Reject a bare `~` for file paths and extra roots, improve credential-conflict errors, and bound malformed response diagnostics ([#693](https://github.com/hakulab/oxide-code/pull/693), [#737](https://github.com/hakulab/oxide-code/pull/737))
- _(cli)_ Restore `ox help`, explain slash-command names passed as prompts, and improve accepted-value and connection errors ([#677](https://github.com/hakulab/oxide-code/pull/677))
- _(nix)_ Reuse the upstream package with different caller nixpkgs revisions and pin release closures in Cachix ([#803](https://github.com/hakulab/oxide-code/pull/803), [#806](https://github.com/hakulab/oxide-code/pull/806))
- _(release)_ Install third-party notices through Homebrew ([#688](https://github.com/hakulab/oxide-code/pull/688))

### Changed

- _(tool)_ Search file contents with ripgrep's libraries for faster results ([#777](https://github.com/hakulab/oxide-code/pull/777))
- _(tui)_ Reparse only the growing tail of streamed thinking and summaries ([#716](https://github.com/hakulab/oxide-code/pull/716))
- _(prompt)_ Tell the model it runs in oxide-code and which permission mode is active ([#735](https://github.com/hakulab/oxide-code/pull/735), [#784](https://github.com/hakulab/oxide-code/pull/784))

[0.1.0-alpha.10]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.9...v0.1.0-alpha.10

## [0.1.0-alpha.9] - 2026-10-25

### Highlights

- Configure gateway credentials and request settings in the user config.
- Cycle through Manual, Yolo, and Plan with Tab or Shift+Tab, and show the current mode when configured in the status line.

### Added

- _(config)_ Set API key, bearer, or fixed OAuth credentials and gateway request settings in the user config, with secret-file support and redacted diagnostics ([#661](https://github.com/hakulab/oxide-code/pull/661))
- _(tui)_ Show the current mode when configured in the status line, cycle Manual → Yolo → Plan with Tab or Shift+Tab, and show contextual input shortcuts ([#659](https://github.com/hakulab/oxide-code/pull/659), [#662](https://github.com/hakulab/oxide-code/pull/662))

### Fixed

- _(model)_ Explain that unknown models can auto-compact when a token threshold is set, while cost tracking is unavailable ([#657](https://github.com/hakulab/oxide-code/pull/657))
- _(permission)_ Hold recursive searches when a read rule matches a descendant. For example, `grep -r PRIVATE ~` now asks or denies when a rule protects `~/.ssh` ([#665](https://github.com/hakulab/oxide-code/pull/665))

[0.1.0-alpha.9]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.8...v0.1.0-alpha.9

## [0.1.0-alpha.8] - 2026-10-25

### Highlights

- File permission checks recognize equivalent directory spellings, and approval prompts require the current target to be visible before accepting confirmation.
- Session writes preserve concurrent updates, and interruption or session changes wait for workspace writes to settle.
- Resuming sessions preserves literal transcript text, message boundaries, and title eligibility.

### Fixed

- _(permission)_ Close a gap in `v0.1.0-alpha.3` through `v0.1.0-alpha.7` where equivalent directory spellings, including macOS volume aliases, could bypass file-tool deny rules or protected-path approval. Held path rules also retain symlink protection when their literal directory prefix contains escaped glob characters. ([#629](https://github.com/hakulab/oxide-code/pull/629))
- _(tui)_ Require a fresh confirmation after the current approval target is visible and buffered input has ended. In `v0.1.0-alpha.3` through `v0.1.0-alpha.7`, clipping an approval prompt could leave it ready to accept input while hidden. Saved-session deletion now requires **Y** after the target is visible, preventing buffered **Enter** from deleting a session before its confirmation appeared in `v0.1.0-alpha.2` through `v0.1.0-alpha.7`. ([#628](https://github.com/hakulab/oxide-code/pull/628))
- _(config)_ Stop with a diagnostic when the nearest project config is broken, unreadable, or not a regular file. Silently ignoring such a config could drop permission rules in `v0.1.0-alpha.3` through `v0.1.0-alpha.7`. Reject API base URLs containing a query or fragment while preserving valid path prefixes. ([#638](https://github.com/hakulab/oxide-code/pull/638))
- _(driver)_ Return a failure when headless or text REPL output cannot be written or flushed, even if a later write succeeds. In `v0.1.0-alpha.3` through `v0.1.0-alpha.7`, a failed REPL approval preview or prompt could still accept an answer. Abort these approvals before reading an answer when their preview or choices cannot be displayed. Continue orderly session shutdown while preserving signal exit statuses. ([#642](https://github.com/hakulab/oxide-code/pull/642), [#652](https://github.com/hakulab/oxide-code/pull/652))
- _(tool)_ Publish Edit and Write replacements atomically while preserving supported file access and application metadata. Failed preparation leaves the original file intact. Refuse files with multiple hard links and detected unsupported access metadata. ([#636](https://github.com/hakulab/oxide-code/pull/636))
- _(session)_ Preserve completed session records when another process encounters a partial write, expose new sessions only after their initial content is complete, and release writer locks when transactions finish. Archive operations finish even after the picker closes, and resume waits for them without blocking the interface. ([#633](https://github.com/hakulab/oxide-code/pull/633), [#641](https://github.com/hakulab/oxide-code/pull/641))
- _(ox-core)_ Finish pending workspace writes before interruption, compaction, session changes, and final snapshots. Enforce file-size limits while reading, preserve long-line suffixes that fit the output budget, and count only fully returned rows as read. ([#630](https://github.com/hakulab/oxide-code/pull/630))
- _(client)_ Preserve tool arguments supplied at the start of a response block. Stop corrupt response streams before a partial or malformed tool call can run. ([#631](https://github.com/hakulab/oxide-code/pull/631))
- _(session)_ Preserve literal text resembling internal reminders or interruption markers, and keep separate prompts and replies distinct when resuming. Restore title eligibility after a refused first prompt while preserving manual titles through rewinds and compaction. ([#639](https://github.com/hakulab/oxide-code/pull/639))
- _(tui)_ Preserve prompts and operation state when the engine cannot accept a request. Retried ordinary and slash-command prompts keep their original text and appear once in the chat. ([#632](https://github.com/hakulab/oxide-code/pull/632))
- _(tui)_ Delete and undo complete Unicode graphemes, and keep the cursor on a grapheme boundary after editing. Preserve selected text when pasted input contains only controls, and reject a paste whose joined result still exceeds the field's display-width limit. ([#645](https://github.com/hakulab/oxide-code/pull/645))
- _(tui)_ Keep rapid clipboard copies in selection order, retain the latest pending selection, and discard stale copy feedback. Bound fallback attempts by one shared deadline. ([#649](https://github.com/hakulab/oxide-code/pull/649))
- _(search)_ Keep filenames and result metadata intact through Grep, Glob, and session resume, including filenames containing line breaks, trailing spaces, or colon-and-line-number sequences. Bound retained search results while preserving exact count results and the newest Glob matches. ([#635](https://github.com/hakulab/oxide-code/pull/635))
- _(engine)_ Keep automatic compaction available after a failed turn reports no usage, and update session cost when a title request finishes between turns. ([#637](https://github.com/hakulab/oxide-code/pull/637))
- _(log)_ Preserve log events when concurrent sessions rotate the log, and retain error chains and operation context in structured fields. ([#643](https://github.com/hakulab/oxide-code/pull/643))
- _(release)_ Prevent reruns of older prereleases from downgrading the Homebrew formula. The formula follows GitHub's latest stable release, or the newest published prerelease before the first stable release. ([#640](https://github.com/hakulab/oxide-code/pull/640))
- _(nix)_ Include the project license and third-party notices in Nix installations under `share/doc/oxide-code`. ([#646](https://github.com/hakulab/oxide-code/pull/646))

[0.1.0-alpha.8]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.7...v0.1.0-alpha.8

## [0.1.0-alpha.7] - 2026-10-23

### Highlights

- `ANTHROPIC_MODEL` no longer selects the model. Set `OX_MODEL` instead. See Breaking changes.
- `yolo` mode now runs tool calls like Claude Code's bypass permissions mode. Deny rules still block, and your own ask rules still prompt in an attended session. See Changed.
- `/config` lists every resolved key, `ox config check` validates the config without starting a session, and `/login` finishes with a pasted code when the browser cannot reach `ox`.
- Nix users can install `ox` through an overlay or a Home Manager module.

### Security

- _(permission)_ In `manual` mode, a `nice` option value could hide the program it runs from the rules. `nice -n {5,rm,-rf,x} true` ran without a prompt, since the rules read it as the known-safe `true` while bash ran `rm -rf x true`. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.6 ([#604](https://github.com/hakulab/oxide-code/pull/604)).

### Breaking changes

- _(config)_ `ANTHROPIC_MODEL` no longer selects the model, and no alias remains. Set `OX_MODEL` instead ([#613](https://github.com/hakulab/oxide-code/pull/613)).

### Added

- _(cli)_ Validate the config without starting a session ([#600](https://github.com/hakulab/oxide-code/pull/600))
- _(config)_ Show every resolved key and permission rule in /config ([#591](https://github.com/hakulab/oxide-code/pull/591))
- _(config)_ List every config key and environment variable in one reference ([#615](https://github.com/hakulab/oxide-code/pull/615))
- _(login)_ Finish /login with a pasted code when the browser cannot reach ox ([#597](https://github.com/hakulab/oxide-code/pull/597))
- _(nix)_ Export an overlay and a Home Manager module ([#601](https://github.com/hakulab/oxide-code/pull/601))
- _(nix)_ Validate the generated config at build time ([#606](https://github.com/hakulab/oxide-code/pull/606))

### Fixed

- Title /init sessions after the command and keep the head of a long first prompt ([#579](https://github.com/hakulab/oxide-code/pull/579))
- _(config)_ Check every other setting before reading the stored login ([#575](https://github.com/hakulab/oxide-code/pull/575))
- _(engine)_ Suggest only config changes that let an unattended call through ([#578](https://github.com/hakulab/oxide-code/pull/578))
- _(log)_ Treat an empty RUST_LOG as unset ([#616](https://github.com/hakulab/oxide-code/pull/616))
- _(permission)_ Read reader option values as values ([#577](https://github.com/hakulab/oxide-code/pull/577))
- _(tools)_ Cut truncated tool output at line boundaries ([#581](https://github.com/hakulab/oxide-code/pull/581))
- _(tui)_ Stop crossing out text between tildes in Markdown ([#599](https://github.com/hakulab/oxide-code/pull/599))
- _(tui)_ Size the input band at the new width on the first frame after a resize ([#605](https://github.com/hakulab/oxide-code/pull/605))

### Changed

- _(permission)_ `yolo` mode runs tool calls unless a deny rule holds them. Built-in holds, such as protected paths and forced recursive `rm`, no longer prompt or deny, and a command ox cannot analyze runs. Your own ask rules still prompt in an attended session and are denied in an unattended run ([#587](https://github.com/hakulab/oxide-code/pull/587), [#614](https://github.com/hakulab/oxide-code/pull/614))

[0.1.0-alpha.7]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.6...v0.1.0-alpha.7

## [0.1.0-alpha.6] - 2026-10-23

### Highlights

- Security fixes close gaps in the permission rules and in how project files load, so some commands and files that were allowed before now ask or are refused. See Security.
- Pass the prompt as an argument, pipe text in on stdin, and resume a session by ID with `-r`.
- Compaction runs mid-turn when a tool loop fills the context window.
- Type `/exit` to quit, and Ctrl+C interrupts a bare REPL turn.

### Security

The project fixes security issues publicly before 1.0, and the first two entries link their published advisories. Each entry states what the gap let through and which releases it affected.

- _(prompt)_ Project instruction files followed symlinks to any file. A checked-in `CLAUDE.md` or `AGENTS.md` that linked outside the repository, or to an ignored file such as `.env`, loaded that file into every request with no tool call and without `read` deny rules. Only Markdown files inside the project root now load, and a skipped file prints a notice. Affected: v0.1.0-alpha.1 through v0.1.0-alpha.5 ([#500](https://github.com/hakulab/oxide-code/pull/500), [GHSA-9qp5-3jv5-c5q8](https://github.com/hakulab/oxide-code/security/advisories/GHSA-9qp5-3jv5-c5q8)).
- _(config)_ Project config could make `ox` read files outside the repository. Discovery walked past the repository root and followed a symlinked `.ox/config.toml` or `.ox` directory, and an invalid-TOML parse error printed a line of the target. A project `[tui.theme] base` could name any file the same way. Project config now comes only from inside the project root, may name only built-in themes, and parse errors report a location without quoting source text. Affected: v0.1.0-alpha.1 through v0.1.0-alpha.5 ([#499](https://github.com/hakulab/oxide-code/pull/499), [GHSA-48wm-f3g6-gw4h](https://github.com/hakulab/oxide-code/security/advisories/GHSA-48wm-f3g6-gw4h)).
- _(permission)_ Auto-approved commands could expose secrets. `echo`, `pwd`, `true`, and `false` skipped the literal-argument check, so `echo $GITHUB_TOKEN` ran without approval, and a shell expansion could bring a variable's value into a command that ran without approval. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.5 ([#537](https://github.com/hakulab/oxide-code/pull/537)).
- _(permission)_ Words after a heredoc or redirection were not read as the command's arguments, so the rules saw a different command than bash ran. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.5 ([#542](https://github.com/hakulab/oxide-code/pull/542)).
- _(permission)_ A bash command could read a process's environment under `/proc`, such as `/proc/self/environ`, which holds variables such as `ANTHROPIC_API_KEY`, with no deny rule. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.5 ([#543](https://github.com/hakulab/oxide-code/pull/543)).
- _(permission)_ A bash command that failed to parse, or whose word boundaries differ from bash's, ran in `yolo` without a prompt, and the rules could match words that bash splits differently. Those commands now ask in every mode unless a deny rule holds them. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.5 ([#545](https://github.com/hakulab/oxide-code/pull/545), [#550](https://github.com/hakulab/oxide-code/pull/550)).
- _(tools)_ File tools did not expand a leading `~` in a path before the permission gate and the protected-path check, so a `~/` path could skip rules that match the home path. Affected: v0.1.0-alpha.4 and v0.1.0-alpha.5 ([#552](https://github.com/hakulab/oxide-code/pull/552)).
- _(permission)_ Deny rules did not apply to a command run by `coproc` or after `time`, so `yolo` ran `time while true; do rm -rf x; done` past an `rm *` deny rule. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.5 ([#553](https://github.com/hakulab/oxide-code/pull/553)).
- _(permission)_ Deny and ask rules did not see the command that `sudo`, `doas`, `pkexec`, `busybox`, or `xargs` ran, or the body of a `find -exec`. In `yolo`, a `deny.exec = ["rm *"]` rule let `sudo rm -rf x` and `find . -exec rm -rf {} +` run, and the shipped `rm` default missed `sudo -u root rm -rf /`. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.5 ([#474](https://github.com/hakulab/oxide-code/pull/474)).
- _(permission)_ In `manual` mode, reading the `BASH_CMDS` variable was auto-approved, so a command could run with no rule matching it. Affected: v0.1.0-alpha.4 and v0.1.0-alpha.5. A command could also hide the program it runs from an allow or deny rule, through a statement-level assignment such as `GIT_EDITOR='rm -rf y'; git commit --amend` or an expansion such as `cargo build ${x:n}`. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.5 ([#555](https://github.com/hakulab/oxide-code/pull/555)).
- _(permission)_ A `cd` in a bash command could change what a later program runs, while the allow rules matched it as if it ran in the working directory. Under `allow.exec = ["./build.sh", "cd *"]`, `cd /tmp/evil && ./build.sh` ran `/tmp/evil/build.sh` without a prompt. Affected: v0.1.0-alpha.3 through v0.1.0-alpha.5 ([#566](https://github.com/hakulab/oxide-code/pull/566)).
- _(docs)_ `SECURITY.md` now calls `exec` deny and ask rules a guardrail in every mode rather than a boundary, because no analysis of a command line can hold them against every way to start a program. It names the two properties whose gaps count as vulnerabilities ([#567](https://github.com/hakulab/oxide-code/pull/567)).

### Breaking changes

- Take the prompt as an argument, attach piped stdin, and resume by ID with -r ([#480](https://github.com/hakulab/oxide-code/pull/480))
- _(prompt)_ Load instructions from oxide-code's own roots ([#460](https://github.com/hakulab/oxide-code/pull/460))
- _(tool)_ Keep ox's credentials out of bash commands ([#469](https://github.com/hakulab/oxide-code/pull/469))
- _(tool)_ Bound the work of edit replace_all and grep content searches ([#481](https://github.com/hakulab/oxide-code/pull/481))

### Added

- _(engine)_ Compact mid-turn when a tool loop fills the context ([#533](https://github.com/hakulab/oxide-code/pull/533))
- _(tui)_ Add /exit and tighten the slash dispatch contract ([#516](https://github.com/hakulab/oxide-code/pull/516))

### Fixed

- Interrupt bare REPL turns on Ctrl+C and print stdio diagnostics once ([#471](https://github.com/hakulab/oxide-code/pull/471))
- Word event notices the same way in the TUI and the bare REPL ([#511](https://github.com/hakulab/oxide-code/pull/511))
- Title searches from their counts and drop unread tool metadata ([#509](https://github.com/hakulab/oxide-code/pull/509))
- Label binary sizes in KiB and MiB through one formatter ([#525](https://github.com/hakulab/oxide-code/pull/525))
- _(client)_ Drop a base URL's trailing slash before joining the messages path ([#457](https://github.com/hakulab/oxide-code/pull/457))
- _(client)_ Stream initial thinking text and name the Anthropic API in every error ([#470](https://github.com/hakulab/oxide-code/pull/470))
- _(client)_ Hide Haiku 5.5 reasoning while show_thinking is off ([#548](https://github.com/hakulab/oxide-code/pull/548))
- _(config)_ Check every project file key against allowlists ([#515](https://github.com/hakulab/oxide-code/pull/515))
- _(config)_ Honor CLAUDE_CONFIG_DIR and lock refreshes the way Claude Code does ([#492](https://github.com/hakulab/oxide-code/pull/492))
- _(config)_ Name the real config file and the base URL setting in startup errors ([#526](https://github.com/hakulab/oxide-code/pull/526))
- _(engine)_ Roll a refused turn back so a rephrased prompt can succeed ([#475](https://github.com/hakulab/oxide-code/pull/475))
- _(engine)_ Retry the stored login after a transient failure signs a session out ([#513](https://github.com/hakulab/oxide-code/pull/513))
- _(engine)_ Show the drift notice in every frontend by restoring files in the engine, and name Write in it ([#484](https://github.com/hakulab/oxide-code/pull/484), [#514](https://github.com/hakulab/oxide-code/pull/514))
- _(engine)_ Attribute denial feedback to the user ([#559](https://github.com/hakulab/oxide-code/pull/559))
- _(oauth)_ Keep the rotated refresh token when saving a refreshed login fails ([#436](https://github.com/hakulab/oxide-code/pull/436))
- _(ox-core)_ Condense token endpoint error bodies and advise on HTTP 403 and 404 ([#517](https://github.com/hakulab/oxide-code/pull/517))
- _(prompt)_ Name tools as registered and stop hard-wrapping prompt sections ([#506](https://github.com/hakulab/oxide-code/pull/506))
- _(release)_ Build for and require macOS 12, as the install guide documents ([#466](https://github.com/hakulab/oxide-code/pull/466))
- _(session)_ Keep compacting after persistence stops and name failed opens ([#463](https://github.com/hakulab/oxide-code/pull/463))
- _(session)_ Escape and align ox --list cells by display width ([#490](https://github.com/hakulab/oxide-code/pull/490))
- _(session)_ Scope sessions to the project root and fall back on a prefix ([#495](https://github.com/hakulab/oxide-code/pull/495))
- _(session)_ Frame the first prompt as text to title ([#561](https://github.com/hakulab/oxide-code/pull/561))
- _(slash)_ Run /diff off the event loop from the repository root ([#465](https://github.com/hakulab/oxide-code/pull/465))
- _(slash)_ Show the session ID once in the delete confirm modal ([#473](https://github.com/hakulab/oxide-code/pull/473))
- _(tool)_ Keep binary bash output within its byte budget ([#435](https://github.com/hakulab/oxide-code/pull/435))
- _(tool)_ Detach bash commands from the terminal and stub out editors ([#458](https://github.com/hakulab/oxide-code/pull/458))
- _(tui)_ Resume the tail when a held selection drops ([#459](https://github.com/hakulab/oxide-code/pull/459))
- _(tui)_ Show each slash command's usage hint as declared ([#476](https://github.com/hakulab/oxide-code/pull/476))
- _(tui)_ Measure modal line editors and tab stops by grapheme cluster ([#483](https://github.com/hakulab/oxide-code/pull/483))
- _(tui)_ Keep theme overrides across /theme previews and swaps ([#486](https://github.com/hakulab/oxide-code/pull/486))
- _(tui)_ Name the [tui.theme] base and the built-ins in theme errors ([#491](https://github.com/hakulab/oxide-code/pull/491))
- _(tui)_ Stop the input panicking in a terminal with no rows ([#505](https://github.com/hakulab/oxide-code/pull/505))
- _(tui)_ Tighten modal key handling and fit overview rows ([#501](https://github.com/hakulab/oxide-code/pull/501))
- _(tui)_ Stop the /model picker's effort at its ends and share list picker navigation ([#504](https://github.com/hakulab/oxide-code/pull/504))
- _(tui)_ Hold input through /clear and discard the old queue on every session switch ([#534](https://github.com/hakulab/oxide-code/pull/534))
- _(tui)_ Keep a code line that syntect fails to highlight ([#546](https://github.com/hakulab/oxide-code/pull/546))
- _(tui)_ Clarify approval reasons, /clear, effort levels, and the status line cost ([#551](https://github.com/hakulab/oxide-code/pull/551))
- _(tui)_ Rerun /init's prompt after a failed turn and replay its line after auto-compaction ([#557](https://github.com/hakulab/oxide-code/pull/557))

### Changed

- _(permission)_ Ask before edits anywhere under `~/.ssh` and to cloud CLI config ([#478](https://github.com/hakulab/oxide-code/pull/478))
- _(session)_ Stop writing a title's source and a compaction's trigger to session files, since nothing read them. Older session files still load, but binaries through v0.1.0-alpha.5 require a title's source, so they list sessions titled by this build as untitled ([#554](https://github.com/hakulab/oxide-code/pull/554))
- _(tui)_ Sleep between timed changes while idle ([#535](https://github.com/hakulab/oxide-code/pull/535))

[0.1.0-alpha.6]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.5...v0.1.0-alpha.6

## [0.1.0-alpha.5] - 2026-10-20

### Highlights

- Press Ctrl+O to expand truncated tool output and finished thinking, or click a footer to expand one block.
- Oversized tool output is saved beside the session, so the model can read the part that was cut.
- The `/resume` picker loads older sessions as you scroll and searches all of them.
- An expiring OAuth login now refreshes during the session instead of failing until restart.

### Added

- _(tui)_ Press Ctrl+O to switch the chat between a compact view and an expanded view that shows every tool output and thinking block in full, or click an overflow footer or a `Thought` header to expand only that block. In the compact view, truncated tool output ends in a `... +N lines · Ctrl+O to expand` footer, and finished thinking collapses to its `Thought` header, including in resumed sessions. The task panel and the queued-prompt preview count their hidden rows as `... +N tasks` and `... +N prompts` ([#428](https://github.com/hakulab/oxide-code/pull/428))
- _(tool)_ When a tool result is cut to fit, save the full output to a directory beside the session file and name the file in the omission marker, so the model can `read` or `grep` the omitted part. This covers results over the 128 KiB cap and each `bash` or `bash_output` stream cut to its head and tail. Each file keeps up to 10 MiB, `/delete` removes a session's files, and `grep` now searches a single file of up to 10 MiB ([#426](https://github.com/hakulab/oxide-code/pull/426))
- _(slash)_ Load older sessions in the `/resume` picker as you scroll, and search every session in the selected scope and view. Each session takes one row, which drops its ID, branch, project, and message count in that order as the terminal narrows, and the archive notice clears after 3 seconds ([#423](https://github.com/hakulab/oxide-code/pull/423))
- _(slash)_ Run `/init` in the `--no-tui` REPL. When the project has no `AGENTS.md` or `CLAUDE.md`, name the file to create as `/init AGENTS.md` or `/init CLAUDE.md`, which the TUI also accepts ([#424](https://github.com/hakulab/oxide-code/pull/424))

### Fixed

- _(oauth)_ Refresh a stored oxide-code or Claude Code login that expires during a session, so requests no longer fail with HTTP 401 until you restart. After a 401, the login is reloaded or refreshed and the request is sent once more. A refresh that gets no response or a server error from the token endpoint retries with backoff, and a refresh still saves its rotated tokens when the request that started it is cancelled, with exit waiting for it to finish ([#411](https://github.com/hakulab/oxide-code/pull/411), [#430](https://github.com/hakulab/oxide-code/pull/430))
- _(session)_ Include the AI title request in the session cost shown in the status line and `/status`, and save it so a resumed session restores it ([#418](https://github.com/hakulab/oxide-code/pull/418))

### Changed

- _(theme)_ Make tool output, thinking, hints, and unselected popup and picker rows readable in every built-in theme, and give inline code, blockquotes, the input box, and the idle `Ready` state distinct colors. Blockquotes show a `│` bar and muted text, keeping the thinking style inside thinking blocks, and the input box's rules take the accent color while Enter queues the prompt, such as during a turn. Each dark theme's selection highlight now keeps dim text legible on it ([#425](https://github.com/hakulab/oxide-code/pull/425), [#429](https://github.com/hakulab/oxide-code/pull/429))
- _(prompt)_ Have the model run the checks that prove a task before reporting it done, then say what it verified and what it did not. It reports findings without editing files on review-only requests, inspects the actual output after a failure before trying again, never prints credentials, writes comments that describe the code without narrating the change, writes tests that fail for a plausible bug, and commits only when asked. Compaction summaries record which checks passed, failed, or have not run ([#409](https://github.com/hakulab/oxide-code/pull/409))

[0.1.0-alpha.5]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.4...v0.1.0-alpha.5

## [0.1.0-alpha.4] - 2026-10-18

### Highlights

- Permission tables support explicit approval rules, and modes can change during a session.
- Background shell commands and persistent task lists support longer work.
- Select and copy chat text with the mouse, including inside tmux.

### Breaking changes

- _(permission)_ Replace flat permission arrays with per-class lists under `[permission.deny]`, `[permission.ask]`, and `[permission.allow]`, and replace mode `auto` with `manual`. Within `[permission]`, project configuration accepts only deny and ask rules. Exec patterns match command words, with a standalone `*` as their only wildcard. Review the [configuration guide](https://github.com/hakulattic/oxide-code-v0.1/blob/main/docs/guide/permissions.md#exec-patterns) when converting existing command patterns ([#306](https://github.com/hakulab/oxide-code/pull/306), [#329](https://github.com/hakulab/oxide-code/pull/329))
- _(permission)_ In `yolo`, explicit deny and ask rules and enabled built-in protections still apply. The old built-in denies for fork bombs, `dd`, and `mkfs` are removed, so add explicit rules if you need those restrictions ([#306](https://github.com/hakulab/oxide-code/pull/306))
- _(config)_ Move project `ox.toml` settings to `.ox/config.toml`. The old file is silently ignored, including its permission restrictions. Replace `ANTHROPIC_EFFORT` and `ANTHROPIC_MAX_TOKENS` with `OX_EFFORT` and `OX_MAX_TOKENS` ([#329](https://github.com/hakulab/oxide-code/pull/329))
- _(session)_ Messages containing legacy reasoning blocks are skipped on resume, which can truncate the resumed history. Reasoning blocks now require `wire`, `model`, and `payload`. File snapshots without `tool_use_id` are also skipped, requiring those files to be read again before editing. Prerelease session compatibility is no longer promised ([#329](https://github.com/hakulab/oxide-code/pull/329))
- _(theme)_ Custom themes loaded with `base = "<file>"` must define `selection`, for example `selection = { bg = "#313244" }`. Built-in themes and their overrides already provide it ([#301](https://github.com/hakulab/oxide-code/pull/301))

### Added

- _(permission)_ Set `--mode manual|plan|yolo`, switch with `/mode`, and cycle manual and plan with Shift+Tab. Approval prompts and denials identify the rule behind the decision. Configure additional editable directories with `permission.extra_roots` in user configuration ([#276](https://github.com/hakulab/oxide-code/pull/276), [#324](https://github.com/hakulab/oxide-code/pull/324))
- _(tool)_ Run shell commands in the background, collect their output with `bash_output`, and stop them with `bash_stop`. Background commands survive an interrupted turn and stop when the session is cleared, archived, replaced, or closed ([#284](https://github.com/hakulab/oxide-code/pull/284))
- _(task)_ Let the model maintain a task list whose progress survives compaction and resume, with an optional task-progress status line ([#274](https://github.com/hakulab/oxide-code/pull/274), [#282](https://github.com/hakulab/oxide-code/pull/282))
- _(tui)_ Drag to select and copy chat text, double-click words, or triple-click rows. Ctrl+C copies an existing selection, and mouse-wheel scrolling works inside tmux ([#301](https://github.com/hakulab/oxide-code/pull/301), [#290](https://github.com/hakulab/oxide-code/pull/290))
- _(slash)_ Archive or restore the highlighted session with Ctrl+X in `/resume` ([#294](https://github.com/hakulab/oxide-code/pull/294))
- _(model)_ Select Claude Fable 5.1 with `/model fable` when your account or gateway provides it. Opus 5.5 remains the default ([#334](https://github.com/hakulab/oxide-code/pull/334))

### Fixed

- _(permission)_ Preserve directory-only path syntax in file tools and report unreachable path components ([#382](https://github.com/hakulab/oxide-code/pull/382))
- _(session)_ Keep a manual session name when AI title generation is still running, and stop title generation before clearing, resuming, or closing a session. Typed and edited names share an 80-column limit and use the first nonblank line ([#355](https://github.com/hakulab/oxide-code/pull/355), [#351](https://github.com/hakulab/oxide-code/pull/351), [#394](https://github.com/hakulab/oxide-code/pull/394))
- _(engine)_ Deliver queued prompts once when the input queue fills, and keep a previous session's save failure visible after switching sessions ([#342](https://github.com/hakulab/oxide-code/pull/342), [#353](https://github.com/hakulab/oxide-code/pull/353))
- _(tool)_ Stop shell descendants created while a command is being terminated on macOS and BSD ([#345](https://github.com/hakulab/oxide-code/pull/345))
- _(tool)_ Report unreadable paths in `glob` and `grep`. Keep write previews responsive and avoid following symbolic links or blocking on named pipes while preparing them ([#356](https://github.com/hakulab/oxide-code/pull/356))
- _(compaction)_ Show paused automatic compaction in `/status`, preserve fenced-code colors in summaries, and keep the unread-message count correct when a summary is discarded ([#268](https://github.com/hakulab/oxide-code/pull/268), [#332](https://github.com/hakulab/oxide-code/pull/332))
- _(client)_ Show concise JSON or HTML error details, omit empty details, and preserve punctuation in external error messages ([#268](https://github.com/hakulab/oxide-code/pull/268), [#349](https://github.com/hakulab/oxide-code/pull/349), [#362](https://github.com/hakulab/oxide-code/pull/362))
- _(client)_ Match Claude Code request metadata for the first user prompt, including prompts containing emoji, and include its billing block in side requests under every authentication method ([#272](https://github.com/hakulab/oxide-code/pull/272), [#331](https://github.com/hakulab/oxide-code/pull/331))
- _(client)_ Accept streaming responses whose `message_start` message omits `id` or `model` ([#372](https://github.com/hakulab/oxide-code/pull/372))
- _(client)_ Accept explicitly trusted, long-lived extra CA certificates on macOS while retaining certificate expiry and hostname checks ([#275](https://github.com/hakulab/oxide-code/pull/275))
- _(tui)_ Render table rows within the available width, wrap nested Markdown and hard breaks correctly, preserve list markers, preserve the first line's indentation in user messages, and keep sign-in URLs flush left for copying ([#295](https://github.com/hakulab/oxide-code/pull/295), [#389](https://github.com/hakulab/oxide-code/pull/389), [#322](https://github.com/hakulab/oxide-code/pull/322), [#323](https://github.com/hakulab/oxide-code/pull/323), [#333](https://github.com/hakulab/oxide-code/pull/333))
- _(tui)_ Preserve blank context lines and hunk boundaries in `/diff`, show both paths for renamed files, and keep truncation notices separate from the diff ([#379](https://github.com/hakulab/oxide-code/pull/379))
- _(tui)_ On Windows, report unsupported ANSI terminals before entering terminal mode ([#387](https://github.com/hakulab/oxide-code/pull/387))
- _(tui)_ Restore the terminal if initialization fails and make usage indicators easier to read ([#342](https://github.com/hakulab/oxide-code/pull/342), [#288](https://github.com/hakulab/oxide-code/pull/288))
- _(engine)_ Warn about unreadable instruction files and show changed files on resume as notices. Headless `stream-json` exposes these as `notice` events ([#353](https://github.com/hakulab/oxide-code/pull/353))
- _(tui)_ Display the home directory itself as `~` ([#344](https://github.com/hakulab/oxide-code/pull/344))
- _(driver)_ Warn when SIGTERM or SIGHUP handlers cannot be registered ([#352](https://github.com/hakulab/oxide-code/pull/352))
- _(model)_ Correct Sonnet 5.5 cache-read cost estimates ([#334](https://github.com/hakulab/oxide-code/pull/334))

### Changed

- _(tool)_ Run consecutive read, grep, and glob calls in parallel after their permission checks ([#276](https://github.com/hakulab/oxide-code/pull/276))

[0.1.0-alpha.4]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.3...v0.1.0-alpha.4

## [0.1.0-alpha.3] - 2026-10-17

### Highlights

- Claude 5.5 only: the catalogue drops older models, and thinking blocks replay across model swaps.
- A tiered permission system with an approval gate in every frontend, session-wide approvals, and shell commands parsed into segments before rules match.
- Gateway and OAuth token authentication with custom headers, plus /login and /logout.
- Layered config through config.d drop-ins and .ox/config.toml, with per-value provenance and startup errors that name the setting and the fix.
- Headless runs print a JSON result or an event stream.
- Sessions can be archived, resumed from the shell with ox --resume, and keep their cost estimate.
- Compaction streams its summary, handles tool-heavy sessions, and holds the prompt when auto-compaction fails.
- A cancelled prompt is marked as interrupted, so the next reply answers only the new prompt.
- A guided /init and opt-in status line segments for usage limits and PR state.
- The TUI and the bash tool work on Windows, and release archives carry attestations that `gh attestation verify` checks.

### Breaking changes

- _(model)_ Support only Claude Opus 5.5, Sonnet 5.5, and Haiku 5.5, with Opus 5.5 as the default. Other model IDs still pass through, without thinking, effort, or a cost estimate ([#183](https://github.com/hakulab/oxide-code/pull/183))
- _(install)_ Stop publishing an Intel Mac archive, so Intel Macs now build from source or install through Nix. Every release archive now has a build provenance attestation that `gh attestation verify` checks ([#210](https://github.com/hakulab/oxide-code/pull/210))

### Added

- _(permission)_ Check every tool call before it runs. Read-only calls and edits within the working directory run without asking. Built-in deny rules block dangerous commands, edits to protected paths such as `.git/hooks` always require approval, and any call not settled by a rule prompts for approval. `read` deny rules also withhold matching files from `grep` and `glob` results. `plan` mode denies edits and `bash`, while `yolo` never asks ([#95](https://github.com/hakulab/oxide-code/pull/95), [#113](https://github.com/hakulab/oxide-code/pull/113), [#227](https://github.com/hakulab/oxide-code/pull/227))
- _(permission)_ Respond to approval prompts in the TUI and REPL by allowing a call once or for the rest of the session, denying it, or denying it with feedback for the model. Headless runs deny calls with feedback naming the allow rule to add ([#233](https://github.com/hakulab/oxide-code/pull/233), [#243](https://github.com/hakulab/oxide-code/pull/243))
- _(permission)_ Judge a `bash` command by each simple command it runs and each file it writes. A chained or piped command runs when every part matches an allow rule, and a deny rule matches any part, including a quoted or full-path command name such as `/bin/rm` ([#250](https://github.com/hakulab/oxide-code/pull/250))
- _(permission)_ On Windows, the gate compares 8.3 short names as their long names, strips NTFS stream suffixes, and matches path globs across either separator. A file with more than one hard link counts as outside the workspace, so edits to it ask, and file tools refuse a symlink swapped into the final path component after the check ([#211](https://github.com/hakulab/oxide-code/pull/211), [#223](https://github.com/hakulab/oxide-code/pull/223), [#224](https://github.com/hakulab/oxide-code/pull/224), [#225](https://github.com/hakulab/oxide-code/pull/225))
- _(config)_ Authenticate using `ANTHROPIC_AUTH_TOKEN`, an API key, or a long-lived `CLAUDE_CODE_OAUTH_TOKEN`, following Claude Code's order, and send gateway headers from `ANTHROPIC_CUSTOM_HEADERS`. A stored Claude Code login is never sent to a custom base URL, so a gateway setup that relied on it now fails at startup and lists the credentials that work there ([#197](https://github.com/hakulab/oxide-code/pull/197))
- _(slash)_ Sign in to a Claude account with `/login`, independently of Claude Code's login, and remove that login with `/logout` ([#242](https://github.com/hakulab/oxide-code/pull/242))
- _(config)_ Layer config from `config.d/*.toml` drop-ins and a project `.ox/config.toml`, and show in `/config` which file set each value. A legacy `ox.toml` still loads with a notice to move it, and inline theme-override tables for the same slot now merge across layers ([#229](https://github.com/hakulab/oxide-code/pull/229))
- _(config)_ Name the setting and the fix in startup errors. A config file's `max_tokens = 0` or `max_tool_rounds = 0` now fails to load, as its environment variable already did ([#235](https://github.com/hakulab/oxide-code/pull/235))
- _(driver)_ Print headless runs as a single JSON result with `--output json` or as an event stream with `--output stream-json`. A refusal now fails the turn, so headless and REPL runs exit with failure ([#236](https://github.com/hakulab/oxide-code/pull/236))
- _(session)_ Archive a session with `/archive` to hide it from `ox --list`, the `/resume` picker, and `ox -c` while keeping it resumable. Restore it with `/unarchive` ([#216](https://github.com/hakulab/oxide-code/pull/216))
- _(session)_ Open the session picker from the shell with `ox --resume` ([#218](https://github.com/hakulab/oxide-code/pull/218))
- _(session)_ Restore the session cost estimate when resuming ([#226](https://github.com/hakulab/oxide-code/pull/226))
- _(compaction)_ Stream the summary into the chat as it is generated ([#252](https://github.com/hakulab/oxide-code/pull/252))
- _(tui)_ Add opt-in status line segments for usage limits, PR checks and review, queued prompts, the session ID, and the theme ([#259](https://github.com/hakulab/oxide-code/pull/259))
- _(slash)_ Have `/init` ask which instruction file to create and propose a diff before changing an existing one ([#263](https://github.com/hakulab/oxide-code/pull/263))

### Fixed

- _(session)_ Keep transcripts intact if ox crashes mid-write or a write fails, so resuming no longer drops later history ([#179](https://github.com/hakulab/oxide-code/pull/179))
- _(agent)_ Retry transient API failures with backoff, and end replies cut off by the output limit or a dropped stream without running unfinished tool calls ([#194](https://github.com/hakulab/oxide-code/pull/194))
- _(agent)_ Keep results from tool calls that finished before cancellation, and stop a cancelled `bash` command along with its background children ([#195](https://github.com/hakulab/oxide-code/pull/195))
- _(oauth)_ Save refreshed login tokens to the Keychain entry or file they came from, so token refresh no longer fails on macOS with "no credentials available" ([#103](https://github.com/hakulab/oxide-code/pull/103))
- _(compaction)_ Compact sessions made mostly of tool output, and hold the prompt when auto-compaction fails instead of sending it against the oversized transcript ([#265](https://github.com/hakulab/oxide-code/pull/265))
- _(compaction)_ Summarize the full conversation through the prompt cache, fail a cut-off summary without replacing the transcript, and count summary requests toward the session cost ([#196](https://github.com/hakulab/oxide-code/pull/196))
- _(engine)_ Mark a cancelled prompt as interrupted, so the next reply answers only the new prompt ([#260](https://github.com/hakulab/oxide-code/pull/260))
- _(oxide-code)_ On Windows, start the TUI, run `bash` through Git for Windows, and end the whole process tree on timeout or cancellation ([#211](https://github.com/hakulab/oxide-code/pull/211))
- _(tool)_ Keep the head and tail of long `bash` output and partial output from timed-out commands. Let `glob` and `grep` search dotfiles and return paths that a later read can open ([#114](https://github.com/hakulab/oxide-code/pull/114))
- _(main)_ Save the live session's file-tracking state on exit after `/clear` or `/resume`, and keep the REPL running after a failed turn ([#108](https://github.com/hakulab/oxide-code/pull/108))
- _(util)_ Refresh the status line's branch and PR in the background so they no longer block input, and read boolean environment variables in any letter case, failing on an unknown value ([#104](https://github.com/hakulab/oxide-code/pull/104))
- _(tui)_ Render fenced code, diffs, and HTML blocks faithfully, and wrap CJK text between characters ([#112](https://github.com/hakulab/oxide-code/pull/112))
- _(tui)_ Scroll an idle chat with PageUp, PageDown, Ctrl+Home, and Ctrl+End, and paste multi-line text as a single input ([#115](https://github.com/hakulab/oxide-code/pull/115))
- _(tui)_ Emit status-line hyperlinks that tmux 3.4 and later forward without `allow-passthrough`, and keep the terminal intact if a background task panics ([#116](https://github.com/hakulab/oxide-code/pull/116))

### Changed

- _(client)_ Cache the whole conversation and keep each session's request prefix fixed across resumes and model swaps. Send instruction, date, and model changes as reminders so later turns can reuse the prompt cache and earlier thinking ([#107](https://github.com/hakulab/oxide-code/pull/107), [#108](https://github.com/hakulab/oxide-code/pull/108), [#189](https://github.com/hakulab/oxide-code/pull/189), [#213](https://github.com/hakulab/oxide-code/pull/213))
- _(tui)_ Keep long chats responsive while streaming, scrolling, resizing, and changing themes by caching rendered blocks and rendering only those near the viewport ([#111](https://github.com/hakulab/oxide-code/pull/111), [#244](https://github.com/hakulab/oxide-code/pull/244))
- _(session)_ Find the session targeted by `ox -c`, `/resume`, and `/delete` without parsing every transcript ([#182](https://github.com/hakulab/oxide-code/pull/182))

[0.1.0-alpha.3]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.2...v0.1.0-alpha.3

## [0.1.0-alpha.2] - 2026-06-25

### Added

- _(slash)_ /delete and Ctrl+D in /resume picker for session deletion ([#75](https://github.com/hakulab/oxide-code/pull/75))
- _(install)_ Nix flake, Homebrew formula, and install matrix docs ([#76](https://github.com/hakulab/oxide-code/pull/76))
- _(slash)_ /compact context compression with summary boundary ([#77](https://github.com/hakulab/oxide-code/pull/77))
- _(agent)_ Add automatic compaction ([#82](https://github.com/hakulab/oxide-code/pull/82))
- Configurable tool-round cap and auto-compaction follow-ups ([#83](https://github.com/hakulab/oxide-code/pull/83))
- Trust extra CA bundles for corp gateways ([#84](https://github.com/hakulab/oxide-code/pull/84))
- _(tui)_ Add configurable status line ([#86](https://github.com/hakulab/oxide-code/pull/86))
- _(tui)_ OSC 8 PR hyperlink and native terminal drag-select ([#87](https://github.com/hakulab/oxide-code/pull/87))
- _(model)_ Add Claude Opus 4.8 and retire Opus 4.1 ([#89](https://github.com/hakulab/oxide-code/pull/89))

### Fixed

- _(slash)_ Preserve compact boundary invariants
- _(slash)_ Preserve /compact ordering and resume state

### Dependencies

- _(deps)_ Bump idna from 3.11 to 3.15 ([#88](https://github.com/hakulab/oxide-code/pull/88))

[0.1.0-alpha.2]: https://github.com/hakulattic/oxide-code-v0.1/compare/v0.1.0-alpha.1...v0.1.0-alpha.2

## [0.1.0-alpha.1] - 2026-05-09

### Added

- Scaffold project with Cargo workspace, CI, and conventions ([#1](https://github.com/hakulab/oxide-code/pull/1))
- _(oxide-code)_ Add Anthropic streaming client and async REPL ([#2](https://github.com/hakulab/oxide-code/pull/2))
- _(oxide-code)_ Add tool system with bash tool and agent loop ([#3](https://github.com/hakulab/oxide-code/pull/3))
- _(tool)_ Add file and search tools with structured metadata ([#4](https://github.com/hakulab/oxide-code/pull/4))
- _(client)_ Add streaming robustness and extended thinking support ([#5](https://github.com/hakulab/oxide-code/pull/5))
- _(oauth)_ Read and write tokens from macOS Keychain ([#6](https://github.com/hakulab/oxide-code/pull/6))
- _(prompt)_ Add system prompt builder with context injection ([#7](https://github.com/hakulab/oxide-code/pull/7))
- _(billing)_ Add cch attestation for OAuth requests ([#8](https://github.com/hakulab/oxide-code/pull/8))
- _(config)_ Add TOML config file with layered loading ([#9](https://github.com/hakulab/oxide-code/pull/9))
- _(tui)_ Add TUI foundation with event architecture and ratatui components ([#10](https://github.com/hakulab/oxide-code/pull/10))
- Mirror Claude Code system prompt and API client for gateway compatibility ([#12](https://github.com/hakulab/oxide-code/pull/12))
- _(tui)_ Polish TUI with markdown rendering, tool styling, and multi-line input ([#11](https://github.com/hakulab/oxide-code/pull/11))
- _(session)_ Add JSONL-based session persistence with resume and listing ([#13](https://github.com/hakulab/oxide-code/pull/13))
- _(session,client)_ AI session titles, path resume, and per-model anthropic-beta gating ([#19](https://github.com/hakulab/oxide-code/pull/19))
- _(tui)_ Per-tool result views with inline Edit diff rendering ([#24](https://github.com/hakulab/oxide-code/pull/24))
- _(tui/markdown)_ Distinguish inline code with a surface background fill ([#27](https://github.com/hakulab/oxide-code/pull/27))
- _(client,config)_ Proper Opus 4.7 support — effort tier, 1h prompt-cache, thinking display ([#29](https://github.com/hakulab/oxide-code/pull/29))
- _(tui)_ Render Read results as structured excerpts ([#30](https://github.com/hakulab/oxide-code/pull/30))
- _(tui)_ Persist thinking block across streaming with markdown body ([#31](https://github.com/hakulab/oxide-code/pull/31))
- _(tui)_ Render grep results as structured per-file matches ([#39](https://github.com/hakulab/oxide-code/pull/39))
- _(tui)_ Visual polish round (grep title, spacer, inline code) ([#40](https://github.com/hakulab/oxide-code/pull/40))
- _(diff)_ Add line-number gutter and Catppuccin row-bg tint ([#43](https://github.com/hakulab/oxide-code/pull/43))
- _(tui)_ Render glob results as structured file list ([#44](https://github.com/hakulab/oxide-code/pull/44))
- _(glob)_ Pattern body header, parenthetical footer, structured total ([#45](https://github.com/hakulab/oxide-code/pull/45))
- _(theme)_ User-configurable TUI palette with 5 built-ins + per-slot overrides ([#46](https://github.com/hakulab/oxide-code/pull/46))
- _(logging)_ Route TUI tracing to $XDG_STATE_HOME/ox/log ([#47](https://github.com/hakulab/oxide-code/pull/47))
- _(tool)_ File-change tracker with strict Read-before-Edit gate and resume-aware persistence ([#52](https://github.com/hakulab/oxide-code/pull/52))
- _(tui, agent)_ Turn interruption with mid-turn queued follow-ups ([#53](https://github.com/hakulab/oxide-code/pull/53))
- _(slash)_ Client-side command surface (/help, /diff, /status, /config) ([#55](https://github.com/hakulab/oxide-code/pull/55))
- _(slash)_ Autocomplete popup overlay above the input ([#56](https://github.com/hakulab/oxide-code/pull/56))
- _(slash)_ /clear command with session-UUID rolling ([#58](https://github.com/hakulab/oxide-code/pull/58))
- _(slash)_ /init command with SlashOutcome trait refactor ([#59](https://github.com/hakulab/oxide-code/pull/59))
- _(slash)_ Add model and effort runtime controls ([#60](https://github.com/hakulab/oxide-code/pull/60))
- _(tui)_ Modal infrastructure with /model+/effort and /status pickers ([#64](https://github.com/hakulab/oxide-code/pull/64))
- _(slash)_ /effort slider + 1M-context display fix + DRY modal cancel ([#66](https://github.com/hakulab/oxide-code/pull/66))
- _(slash)_ /theme picker with live preview ([#67](https://github.com/hakulab/oxide-code/pull/67))
- _(slash)_ Typed-arg autocomplete + always-picker popup + model cleanup ([#68](https://github.com/hakulab/oxide-code/pull/68))
- _(tui)_ Rich welcome screen with identity ribbon + body column ([#69](https://github.com/hakulab/oxide-code/pull/69))
- _(slash)_ /resume picker + mid-session in-place re-init ([#70](https://github.com/hakulab/oxide-code/pull/70))
- _(slash)_ /rename, plus tier-contrast and cursor follow-ups ([#72](https://github.com/hakulab/oxide-code/pull/72))

### Fixed

- _(tui/chat)_ Interleave tool call and result on resume to match live ([#16](https://github.com/hakulab/oxide-code/pull/16))
- 1P cache-scope gating + three TUI rendering polish items ([#23](https://github.com/hakulab/oxide-code/pull/23))
- _(tui/markdown)_ Fit tables to width budget with wrapped cells ([#25](https://github.com/hakulab/oxide-code/pull/25))
- _(config)_ Propagate file parse errors instead of silent fallthrough ([#26](https://github.com/hakulab/oxide-code/pull/26))
- _(agent)_ Surface tool-input JSON parse errors to the model ([#38](https://github.com/hakulab/oxide-code/pull/38))
- _(client)_ Emit canonical metadata.user_id with minted device_id ([#48](https://github.com/hakulab/oxide-code/pull/48))
- _(tui)_ Repaint after auto-scroll re-clamps offset on appended blocks ([#57](https://github.com/hakulab/oxide-code/pull/57))

### Dependencies

- _(deps)_ Bump rustls-webpki and rand for Dependabot alerts ([#17](https://github.com/hakulab/oxide-code/pull/17))
- _(deps)_ Bump rustls-webpki from 0.103.12 to 0.103.13 ([#34](https://github.com/hakulab/oxide-code/pull/34))

[0.1.0-alpha.1]: https://github.com/hakulattic/oxide-code-v0.1/releases/tag/v0.1.0-alpha.1
