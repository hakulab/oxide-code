# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.5.0] - 2027-01-02

### Highlights

- The interactive TUI adopts a unified 2D dock and pane layout around the conversation canvas, hosting `Agents`, `SideChat`, `Diff`, `Sessions`, and `PluginView` across left, right, and bottom docks with responsive narrow-terminal projection, mouse divider dragging, `/layout` commands, and persisted layout state.
- Skills move out of `ox-core` into the standalone auto-enabled `ox-plugin-skills` plugin (retaining `/skills`, `/<skill>`, inline `$skill` expansion, conditional auto-activation, and compaction preservation), paired with a bundled static model catalog and `ox models sync` / `list` / `info` commands.
- Workspace and model control expand with switchable prompt profiles (`/profile` and `@<role>` model aliases), deterministic `ox-plugin-guard` `[commands]` and `[mcp]` policy rules, and provider-native `server_tools`, `extra_body`, inline citations, and `pause_turn` continuations.
- TUI and plugin UI extensibility add pluggable `/palette` selection overrides, two-tier inline composer ghost text (`PromptHistory` plus `prompt/suggest`), `?` shortcut access to `/help`, and clickable `SurfaceHitRegion` interactivity in plugin views such as `/stats`.
- Operational ergonomics improve with dynamic stdio `env_commands` in `ox-plugin-mcp`, per-provider HTTP proxy configuration, automatic idle daemon restarts on binary or config mismatch, and a refreshed docs site with tactile `<kbd>` keycaps, collapsible sidebar groups, and `/llms.txt`.

### Added

#### Interactive TUI and Plugin UI

- _(tui)_ Implement a unified 2D dock and pane layout around the primary conversation canvas:

  - Add configurable `left`, `right`, and `bottom` docks under `[tui.layout.docks]` and `[tui.layout.panes]` hosting `Agents`, `SideChat`, `Diff`, `Sessions`, and `PluginView`, with clickable tabs, close buttons, mouse divider dragging, double-click ratio reset, and responsive side-to-bottom demotion below `side_breakpoint` ([#2231](https://github.com/hakulab/oxide-code/pull/2231), [#2234](https://github.com/hakulab/oxide-code/pull/2234))
  - Add keyboard focus cycling (`Alt+[` / `Alt+]`, `Ctrl+X [` / `Ctrl+X ]`), pane resizing (`Alt+Shift+Left` / `Alt+Shift+Right`, `Ctrl+X <` / `Ctrl+X >`), and `/layout` slash commands ([#2231](https://github.com/hakulab/oxide-code/pull/2231), [#2234](https://github.com/hakulab/oxide-code/pull/2234))
  - Add the dockable `Agents` pane (`Alt+A` / `Ctrl+X Ctrl+A`) tracking the root session, attached sessions, active subagents, plugin tasks, unread badges, and a collapsible finished group, while persisting runtime dock geometry and slot overrides atomically to `$XDG_STATE_HOME/ox/ui-state.toml` ([#2231](https://github.com/hakulab/oxide-code/pull/2231), [#2234](https://github.com/hakulab/oxide-code/pull/2234))

- _(tui,plugins)_ Add pluggable `/palette` overrides, `host/select`, and `host/list_commands` so plugins can present structured filterable selection pickers, inspect available commands, and return `command`, `action`, or `none` outputs while pausing active RPC timeouts during interactive human prompts ([#2210](https://github.com/hakulab/oxide-code/pull/2210))

- _(tui,protocol)_ Add two-tier inline composer ghost text combining local `PromptHistory` prefix completion with debounced non-blocking `prompt/suggest` plugin RPCs, accepted with `Tab` or `Right` at end of input and dismissed with `Esc` ([#2208](https://github.com/hakulab/oxide-code/pull/2208))

- _(tui)_ Open the searchable `/help` overlay when pressing `?` on an empty composer, side-chat, or session-picker search input, or while the task strip, agents pane, diff pane, or a plugin view is focused ([#2232](https://github.com/hakulab/oxide-code/pull/2232), [#2234](https://github.com/hakulab/oxide-code/pull/2234))

- _(tui,stats,protocol)_ Add clickable `SurfaceHitRegion` support in plugin views (`SlashCommand`, `Reinvoke`, and local footer `Inspect` actions), enabling clickable activity heatmap day cells and sortable breakdown column headers (`--sort <key>`) in `/stats` ([#2206](https://github.com/hakulab/oxide-code/pull/2206))

#### Models, Profiles, and Plugins

- _(catalog,ox)_ Ship a bundled static model catalog with layered user (`$XDG_CONFIG_HOME/ox/models.toml`) and trusted project (`.ox/models.toml`) partial overlays alongside `ox models sync`, `ox models list`, and `ox models info` commands backed by `models.dev` ETag caching ([#2204](https://github.com/hakulab/oxide-code/pull/2204), [#2207](https://github.com/hakulab/oxide-code/pull/2207), [#2215](https://github.com/hakulab/oxide-code/pull/2215))
- _(profiles,tui)_ Add switchable top-level prompt profiles with `default_profile`, `--no-profile`, prompt `sections` / `exclude_sections` filtering, `@<role>` `model_roles` aliases across TOML and Markdown profiles, and interactive `/profile [name | none]` switching in standalone TUI sessions ([#2212](https://github.com/hakulab/oxide-code/pull/2212))
- _(guard)_ Add deterministic Stage 1 `[commands]` and `[mcp]` permission policy sections to `ox-plugin-guard` supporting `allow`, `ask`, and `deny` lists, compound shell command splitting with `deny > ask > allow` precedence, `<server>:<tool>` MCP shorthand normalization, and non-weakening Layer 2 project overlays ([#2211](https://github.com/hakulab/oxide-code/pull/2211))
- _(doctor,protocol,plugins)_ Add additive `PluginManifest.diagnostics` to `ox-protocol` so `ox doctor` probes plugins in the inspected workspace and reports `plugin:<plugin_name>:<diag_name>` checks, including migrated `ox-plugin-guard` policy diagnostics ([#2202](https://github.com/hakulab/oxide-code/pull/2202))

#### Providers, MCP, and Daemon

- _(client,tui,acp)_ Support provider-native `server_tools` and `extra_body` configuration on providers and models with inline `citations` (`Sources:` footers buffered cleanly during streaming) and automatic `pause_turn` continuation across Anthropic, OpenAI Responses, and Google Gemini wires ([#2214](https://github.com/hakulab/oxide-code/pull/2214))
- _(mcp)_ Add `env_commands` to `ox-plugin-mcp` stdio server configs to resolve dynamic environment variables without shell wrappers ([#2217](https://github.com/hakulab/oxide-code/pull/2217))
- _(config,doctor)_ Add per-provider `proxy_url` and `proxy_url_file` configuration with credential redaction and `ox doctor` validation ([#2217](https://github.com/hakulab/oxide-code/pull/2217))
- _(daemon)_ Detect binary path, version, and `OX_CONFIG` mismatches against a running `ox daemon` and automatically restart idle daemons (`onlyIfIdle`), while preserving active sessions with a warning and standalone fallback in `"auto"` mode ([#2216](https://github.com/hakulab/oxide-code/pull/2216))

### Changed

- _(plugins,core)_ Extract skill discovery, prompt indexing, `load_skill`, `/skills`, inline `$skill` expansion, conditional `PostToolUse` auto-activation, and `PreCompact` active-skill preservation out of `ox-core` into the auto-enabled official `ox-plugin-skills` plugin built on additive `context_tags`, `pinned_context`, and `inline_trigger` protocol primitives ([#2205](https://github.com/hakulab/oxide-code/pull/2205))
- _(docs,website)_ Upgrade the documentation site with tactile `<kbd>` chord keycaps, collapsible secondary sidebar groups, `/llms.txt` generation, an Essential Shortcuts overview, grouped slash command tables, and a CLI subcommands overview ([#2229](https://github.com/hakulab/oxide-code/pull/2229))

### Fixed

- _(guard,mcp)_ Harden plugin shell parsing and prompt-fetch cancellation:

  - Harden `ox-plugin-guard` shell parsing against ANSI-C quoting (`$'...'`) so escaped executables and heredoc delimiters cannot bypass rules and `allow` fails closed on ANSI-C constructs ([#2226](https://github.com/hakulab/oxide-code/pull/2226))
  - Race `$/cancelRequest` against `ox-plugin-mcp` `command/list` prompt fetches so cancellation unwinds promptly ([#2226](https://github.com/hakulab/oxide-code/pull/2226))

- _(tui)_ Fix subagent focus gating and fullscreen overlay transitions:

  - Gate queued Root prompt dispatch on Root busy state when a focused subagent is running ([#2222](https://github.com/hakulab/oxide-code/pull/2222))
  - Install replacement overlays before closing fullscreen views so queued permissions do not surface underneath ([#2222](https://github.com/hakulab/oxide-code/pull/2222))
  - Track Root busy state in `PromptWaitTracker` so subagent focus changes do not trigger spurious `IdlePrompt` hooks ([#2222](https://github.com/hakulab/oxide-code/pull/2222))

- _(daemon,acp,ox)_ Fix daemon lifecycle races, attach defaults, and CLI catalog loading:

  - Prevent dropped `CheckAutoClose` wakeups and leaked hydrated sessions on failed `session/load` attaches ([#2221](https://github.com/hakulab/oxide-code/pull/2221))
  - Await plugin manifest refresh completion before returning RPC responses and guard `daemon/shutdown` against concurrent disconnect races ([#2221](https://github.com/hakulab/oxide-code/pull/2221))
  - Initialize `ox attach` with the daemon session's working directory and standardize `ox models` catalog loading on `$XDG_CONFIG_HOME/ox/models.toml` ([#2225](https://github.com/hakulab/oxide-code/pull/2225))

- _(core,nix)_ Harden provider replay, catalog overlays, cancellation, protocol crates, and Nix packaging:

  - Stamp provider wire provenance on reasoning and tool-call blocks so cross-provider replay omits incompatible opaque signatures, and surface malformed OpenAI Responses `function_call` frames as stream parse errors ([#2224](https://github.com/hakulab/oxide-code/pull/2224))
  - Require exact model ID matches in catalog overlays and check cancellation before mutating `PreToolUse` arguments ([#2223](https://github.com/hakulab/oxide-code/pull/2223))
  - Harden `ox-jsonrpc` panic replies and `ox-oauth` loopback callback validation and lock-drop unblocking ([#2220](https://github.com/hakulab/oxide-code/pull/2220))
  - Preserve system `XDG_DATA_DIRS` defaults in the Nix wrapper ([#2225](https://github.com/hakulab/oxide-code/pull/2225))

[0.5.0]: https://github.com/hakulab/oxide-code/compare/v0.4.2...v0.5.0

## [0.4.2] - 2027-01-02

### Added

- _(core,acp,tui)_ Add live runtime concurrency throttling for parallel read-only tool calls via `/concurrency [N | unlimited]` (with single-token tab completion) and ACP `session/set_config_option` (`max_parallel_tool_calls`), applying mid-run updates to subsequent waves and propagating live to spawned subagents ([#2174](https://github.com/hakulab/oxide-code/pull/2174))
- _(tui)_ Disable line wrapping in the `/diff` side pane and add horizontal scrolling (`Left` / `h`, `Right` / `l`, `0` to reset, horizontal mouse wheel) with overflow markers (`‹` / `›`, or `<` / `>` in ASCII mode), moving changed-file navigation to `[` and `]` ([#2173](https://github.com/hakulab/oxide-code/pull/2173))

### Changed

- _(tui)_ Unify above-input chrome into a top-down activity / steering layer and a bottom-anchored rail layer so system notices, action hints, tips, and jump-to-bottom pills stay pinned flush above the input box even with multiple queued steering messages, occlude underlying chrome behind floating overlays and their bottom gap, and show terminal-aware send-now hints (such as `Alt+Enter send now` when Kitty keyboard enhancement is unavailable) ([#2183](https://github.com/hakulab/oxide-code/pull/2183))
- _(tui)_ Compact `/resume` session rows by dropping model IDs, omitting shared directory labels while disambiguating colliding basenames, shortening relative ages (`now`, `<N>m`, `<N>h`, `<N>d`), and unifying full-row selection highlights and semantic status colors across `/resume`, inspector, searchable lists, completion popups, and the task strip ([#2180](https://github.com/hakulab/oxide-code/pull/2180))
- _(docs,previews)_ Upgrade the 6-act 4K hero demo to 60 fps with streaming side-chat replies, centered fading keyboard HUD pills, and smooth animated mouse pointer interactions, embed the MP4 natively in `README.md` (dropping the redundant animated WebP), and tighten user-facing reference docs, Mermaid diagrams, and the new TUI layer architecture guide ([#2177](https://github.com/hakulab/oxide-code/pull/2177), [#2182](https://github.com/hakulab/oxide-code/pull/2182), [#2183](https://github.com/hakulab/oxide-code/pull/2183), [#2185](https://github.com/hakulab/oxide-code/pull/2185), [#2187](https://github.com/hakulab/oxide-code/pull/2187))

### Fixed

- _(daemon,acp,tui)_ Fix daemon-mode `/rewind` and non-`Head` `/fork` support, keep the previous session attached when a switch fails, preserve daemon compaction error messages and cancellation, fail fast on concurrent daemon auto-start socket races, honor `ox run --resume` / `--continue` workspace matching and SIGINT / SIGTERM cancellation, and add structured daemon lifecycle and plugin shutdown logging (`ox doctor` now labels `stderr log:` distinctly from structured `ox.log`) ([#2175](https://github.com/hakulab/oxide-code/pull/2175), [#2178](https://github.com/hakulab/oxide-code/pull/2178))
- _(core,plugins,acp)_ Verify adjacent file snapshot continuity before coalescing during rewind, omit root-only `exit_plan_mode` hints in subagents, atomically re-negotiate plugin manifests on restart / invoke, isolate `ox plugin test` XDG directories, forward `$/cancelRequest` into `ox-plugin-mcp` reconnects and `ox-plugin-auth-openai` operations, enforce `max_tokens` truncation checks in `ox-plugin-goal`, handle DST fall-back folds in `ox-plugin-schedule`, and enforce `timeout_secs` on detached ACP bash commands ([#2176](https://github.com/hakulab/oxide-code/pull/2176))

[0.4.2]: https://github.com/hakulab/oxide-code/compare/v0.4.1...v0.4.2

## [0.4.1] - 2026-12-31

### Added

- _(tui)_ Show structured subagent status with task description, current phase, active tool detail, and turn count in the background task strip, and indent children of expanded Focus-mode tool-call groups with connected Unicode / ASCII tree guides ([#2158](https://github.com/hakulab/oxide-code/pull/2158))
- _(tui)_ Number attachment chips monotonically per session across transcript messages, queued steering rows, daemon replay, and the composer so attachment indices stay consistent across submits, recalls, rewinds, and forks ([#2164](https://github.com/hakulab/oxide-code/pull/2164))
- _(tui)_ Support `Esc` (with an empty composer while busy and steering is queued) and `Alt+Enter` alongside `Ctrl+Enter` for `steer-interrupt` so terminals without Kitty keyboard enhancement (such as `tmux`) can interrupt and send queued steering immediately, and surface daemon steering-promotion errors as TUI warning toasts ([#2165](https://github.com/hakulab/oxide-code/pull/2165))

### Changed

- _(guard)_ Make `[auto_classifier]` return decisive `allow` or `deny` verdicts, forwarding `tool_read_only` context, allowing bounded reversible external actions explicitly requested by the user, and denying destructive, irreversible, unsolicited external, or unjustified unsandboxed `bash` actions, while keeping `on_error = "ask"` and custom three-way `PermissionRequest` rules unchanged ([#2163](https://github.com/hakulab/oxide-code/pull/2163))
- _(tui)_ Unify above-input status chrome into a single priority-ordered system status row (notices, then contextual action hints, then tips when the `hints` slot is omitted) that stays single-row on narrow viewports for hints and tips, and expand the pending steering strip from 3 to up to 8 viewport-responsive rows ([#2159](https://github.com/hakulab/oxide-code/pull/2159))
- _(docs,previews)_ Redesign the 6-act 4K MP4 hero demo and unified TUI preview scenes, restructure dense reference documentation sections and sync them with current behavior, and polish Mermaid diagrams and shell examples ([#2150](https://github.com/hakulab/oxide-code/pull/2150), [#2166](https://github.com/hakulab/oxide-code/pull/2166), [#2167](https://github.com/hakulab/oxide-code/pull/2167))

### Fixed

- _(core,daemon,acp)_ Harden runtime, daemon, and session lifecycle edge cases:

  - Emit terminal stream parse errors on mid-stream Gemini SSE `error` and `promptFeedback` block frames, persist mid-stream steering messages atomically in one `SessionStore` transaction, and bind lazily created child sessions and leases onto promoted foreground subagents so auto-compaction and per-turn cost rollups target the child session ([#2157](https://github.com/hakulab/oxide-code/pull/2157))
  - Unlink the daemon Unix socket immediately on shutdown while keeping the companion lock active until teardown finishes, honor `steer_if_busy: false` in standalone `host/enqueue_prompt` by queuing for the next turn when busy, preserve idle-detached auto-close on hydrated sessions after a failed attach, and canonicalize workspace `workdir` paths before resolving pooled plugins ([#2157](https://github.com/hakulab/oxide-code/pull/2157))

- _(plugins)_ Harden official plugin lifecycle, security, and cancellation behavior:

  - Tag `Stop` hook inputs with `is_subagent` so `ox-plugin-goal` ignores subagent completions, and escape XML delimiter tags in `ox-plugin-goal` verifier and completeness-gate prompts ([#2157](https://github.com/hakulab/oxide-code/pull/2157))
  - Ignore missing or mismatched OAuth `state` callbacks with HTTP 400 in `ox-plugin-auth-openai` and `ox-plugin-mcp` so local probes or browser reloads cannot abort an active login, dispatch `ox-plugin-schedule` handlers asynchronously with clean teardown on re-initialization, forward `$/cancelRequest` into `ox-plugin-mcp` server reconnects, and prune expired circuit-breaker entries in `ox-plugin-guard` ([#2157](https://github.com/hakulab/oxide-code/pull/2157))

- _(statusline,stats)_ Align the `plain` statusline flush-left and flush-right with `pill` and `powerline`, share the 1-cell context usage icon (falling back to `Ctx:` on ASCII) and clickable `/effort` reasoning-effort indicator across all three statusline styles, trim redundant `/stats` helper copy, and collapse the `/stats` HTML heatmap detail panel until a day cell is inspected ([#2156](https://github.com/hakulab/oxide-code/pull/2156))

- _(tui)_ Harden narrow-viewport rendering by capping searchable list overlay rows to the available inner height, dropping optional blank spacers before session rules in short confirm and permission prompts so action buttons stay visible, using grapheme-safe left truncation for NFD combining marks and VS16 emoji in diff pane headers, and requiring at least two body columns past line-number prefixes so wide CJK characters render ([#2155](https://github.com/hakulab/oxide-code/pull/2155))

- _(website)_ Keep description columns readable in mobile scrollable reference tables by wrapping long non-compact first-column commands and raising minimum prose column widths on narrow viewports ([#2168](https://github.com/hakulab/oxide-code/pull/2168))

[0.4.1]: https://github.com/hakulab/oxide-code/compare/v0.4.0...v0.4.1

## [0.4.0] - 2026-12-31

### Highlights

- Local `ox`, `ox chat`, and `ox run` sessions now route through `ox daemon` automatically by default via `[daemon].enabled = "auto"`, pairing with full interactive TUI daemon integration including `/detach`, live `/resume` badges, TTY `ox attach`, interactive `PluginView` overlays, `!cmd` context injection, synced daemon steering queues, attach replay of slash commands and usage, daemon `/model` and `/doctor`, and strict `OX_CONFIG` and `Continue untrusted` boundary enforcement.
- Pluggable provider authentication arrives across `ox-protocol`, `ox-core`, `ox auth`, and interactive `/login`, shipping with the out-of-process `ox-plugin-auth-openai` plugin for OpenAI ChatGPT / Codex OAuth 2.0 + PKCE and headless device-code login with live cross-process credential updates and deduplicated HTTP 401 refresh retries.
- `ox-plugin-guard` and `ox-plugin-goal` are auto-enabled out of the box (starting sessions in `Auto` mode with zero-prompt workspace edits and uncapped autonomous goal loops via `/goal`), alongside `ox-plugin-schedule` for daemon-global timers and timezone-aware cron schedules via `/schedule` with on-demand hydration of stopped sessions, built on additive `host/standing_state`, `host/notice`, and `host/enqueue_prompt` primitives.
- Execution concurrency and long-running reliability step forward with contiguous parallel waves for read-only tool calls, concurrent NDJSON request dispatch and `$/cancelRequest` cancellation in `ox-plugin-mcp`, parallel plugin startup and `ox doctor` probing, non-blocking `SessionStore` SQLite offloading, unified `BackoffPolicy` retries with a `180s` stream read timeout, and automatic 60s transient compaction recovery.
- Interactive TUI, stats, and packaging expand with in-place focusable subagent sessions, a themed workspace trust modal, scrollable permission modals, centered system-status-row jump-to-bottom pills, calendar and Wrapped `/stats` reports with HTML / JSON / Markdown export, the bundled `essentials` resource package from `hakulab/plugins`, and unified Nix / Home Manager wrapper assembly via `lib.mkOx`.

### Added

#### Daemon and Interactive TUI

- _(daemon,tui,acp)_ Integrate the interactive TUI with `ox daemon` over Unix sockets:

  - Add `/detach`, live session badges in `/resume`, TTY TUI launching in `ox attach [session-id]` with `--raw` and `--observer` modes, `ox doctor` daemon diagnostics, and `systemd` and `launchd` templates under `contrib/daemon/` ([#2031](https://github.com/hakulab/oxide-code/pull/2031), [#2043](https://github.com/hakulab/oxide-code/pull/2043), [#2082](https://github.com/hakulab/oxide-code/pull/2082))
  - Add interactive `PluginView` overlays via `_session/invoke_plugin_command`, `!cmd` shell context injection via `_session/inject_context`, daemon-advertised slash commands, and welcome-banner daemon badges with plugin and skill counts ([#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2049](https://github.com/hakulab/oxide-code/pull/2049), [#2080](https://github.com/hakulab/oxide-code/pull/2080), [#2083](https://github.com/hakulab/oxide-code/pull/2083), [#2084](https://github.com/hakulab/oxide-code/pull/2084))
  - Add private `_session/rewind`, `_session/compact`, `_session/btw`, `_session/detach_task`, and `_session/context_metadata` RPCs alongside `session/fork` `readOnly` support ([#2024](https://github.com/hakulab/oxide-code/pull/2024))

- _(tui,core,acp)_ Support focusing subagent sessions in place inside the main TUI viewport with clickable `Root` breadcrumbs, persisted history hydration, target-scoped permission caches and unfocused `[! perm]` badges, and live message / steering submission for local subagents ([#2034](https://github.com/hakulab/oxide-code/pull/2034))

#### Provider Authentication

- _(auth,plugins,tui)_ Add pluggable provider authentication across protocol, core, CLI, and TUI:

  - Add vendor-neutral provider authentication plugin RPCs covering `auth/resolve`, `auth/login`, `auth/status`, `auth/logout`, and `auth/challenge` ([#2039](https://github.com/hakulab/oxide-code/pull/2039))
  - Add `auth_plugin`, `auth_account`, and `wire_hints` provider config with deduplicated HTTP 401 refresh retries, `ox auth login|status|logout`, and interactive TUI `/login [provider] [--device] [--no-browser]` working across standalone and daemon-attached sessions ([#2041](https://github.com/hakulab/oxide-code/pull/2041), [#2045](https://github.com/hakulab/oxide-code/pull/2045), [#2047](https://github.com/hakulab/oxide-code/pull/2047), [#2112](https://github.com/hakulab/oxide-code/pull/2112))

- _(plugins)_ Add the official out-of-process `ox-plugin-auth-openai` plugin for OpenAI ChatGPT / Codex OAuth 2.0 + PKCE:

  - Support loopback callback login, automatic headless device-code fallback on SSH or occupied ports, and automatic enablement when referenced by a provider ([#2042](https://github.com/hakulab/oxide-code/pull/2042), [#2045](https://github.com/hakulab/oxide-code/pull/2045), [#2046](https://github.com/hakulab/oxide-code/pull/2046))
  - Persist file-locked `0600` credentials at `$XDG_STATE_HOME/ox/openai-auth.json` with serialized refresh-token rotation, live disk reads across daemon sessions without restart, and cancellable lock waits ([#2042](https://github.com/hakulab/oxide-code/pull/2042), [#2077](https://github.com/hakulab/oxide-code/pull/2077), [#2109](https://github.com/hakulab/oxide-code/pull/2109), [#2113](https://github.com/hakulab/oxide-code/pull/2113))

#### Autonomous Plugins and Protocol

- _(protocol,core,tui)_ Add strictly additive host primitives and TUI status wiring for standing plugins:

  - Add `host/standing_state`, `host/notice`, and `host/enqueue_prompt` (with `steer_if_busy`) host callbacks, `PluginCapabilities.standing_hooks`, bounded `HookInput.recent_messages` on `Stop` hooks, and standalone `host/enqueue_prompt` wiring ([#2027](https://github.com/hakulab/oxide-code/pull/2027), [#2036](https://github.com/hakulab/oxide-code/pull/2036), [#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2119](https://github.com/hakulab/oxide-code/pull/2119))
  - Add `SessionEnd` `reason = "close"` tagging, daemon workspace retention while standing hooks remain active, and `NoticeSeverity::Accent` with live elapsed timers and a `[chrome.accent]` theme slot in `ox-tui` ([#2027](https://github.com/hakulab/oxide-code/pull/2027), [#2033](https://github.com/hakulab/oxide-code/pull/2033), [#2101](https://github.com/hakulab/oxide-code/pull/2101))

- _(plugins)_ Add the official `ox-plugin-goal` plugin for autonomous multi-round goal loops and opt-in single-turn completeness gates:

  - Auto-enable `ox-plugin-goal` by default with uncapped `max_rounds` and `max_duration_secs`, `/goal`, deferred `goal_status` / `goal_update` / `goal_report` tools, and the bundled `goal` skill ([#2029](https://github.com/hakulab/oxide-code/pull/2029), [#2116](https://github.com/hakulab/oxide-code/pull/2116))
  - Add per-session `0600` state persistence, non-weakening `.ox/goal.toml` budget overlays, automatic pause on explicit root-session close, and restart-safe standing-state tracking ([#2029](https://github.com/hakulab/oxide-code/pull/2029), [#2037](https://github.com/hakulab/oxide-code/pull/2037), [#2101](https://github.com/hakulab/oxide-code/pull/2101), [#2119](https://github.com/hakulab/oxide-code/pull/2119))

- _(plugins,daemon)_ Add the official `ox-plugin-schedule` plugin for interval, one-shot, and 5-field timezone-aware cron schedules:

  - Add `/schedule`, session-scoped `schedule_create` / `schedule_list` / `schedule_cancel` tools, misfire skip protection, and file-locked `0600` persistence ([#2030](https://github.com/hakulab/oxide-code/pull/2030), [#2037](https://github.com/hakulab/oxide-code/pull/2037))
  - Add daemon-global singleton pooling (`OX_SCHEDULE_SCOPE=global`) and on-demand hydration of stopped persisted sessions with atomic idle-detached auto-close ([#2105](https://github.com/hakulab/oxide-code/pull/2105))

#### Concurrency and MCP

- _(core,protocol,tui)_ Execute contiguous runs of `parallel_safe` read-only tool calls concurrently (unbounded by default with optional `max_parallel_tool_calls` cap) with additive `ToolDefinition::parallel_safe`, deterministic sequential pre-flight / permission / commit ordering, and preserved multi-tool `Running {count} tools...` activity status in `ox-tui` ([#2099](https://github.com/hakulab/oxide-code/pull/2099), [#2104](https://github.com/hakulab/oxide-code/pull/2104), [#2120](https://github.com/hakulab/oxide-code/pull/2120))
- _(mcp)_ Upgrade `ox-plugin-mcp` to concurrent NDJSON request dispatch with `$/cancelRequest` support (`capabilities.cancellation = true`), overlapped `tools/list` and `prompts/list` discovery, `annotations.readOnlyHint` propagation to `parallel_safe`, sibling-safe HTTP reconnects, and cancellable management commands and token-store locks ([#2106](https://github.com/hakulab/oxide-code/pull/2106), [#2109](https://github.com/hakulab/oxide-code/pull/2109), [#2113](https://github.com/hakulab/oxide-code/pull/2113))

#### Stats, Packages, and Nix

- _(stats)_ Expand `/stats` with `90d`, calendar month (`YYYY-MM`), calendar year (`YYYY`), and custom (`YYYY-MM-DD..YYYY-MM-DD`) ranges, `Providers`, `Projects`, and `Subagents` tabs, `Active time` and `Peak hour` highlights, local activity rhythm charts, calendar-aware Wrapped HTML reports, and `/stats report --format html|json|md` export ([#2022](https://github.com/hakulab/oxide-code/pull/2022), [#2026](https://github.com/hakulab/oxide-code/pull/2026))
- _(packages,nix)_ Bundle the `essentials` resource package from `hakulab/plugins` alongside `packages/default` in Nix, Home Manager (adding `programs.oxide-code.resourcePackages`), and release archives, expose `lib.mkOx`, `programs.oxide-code.finalPackage`, and `programs.oxide-code.extraWrapperArgs`, document packages in `docs/reference/extensions/packages.md`, and add automated bundled-resource smoke verification ([#2053](https://github.com/hakulab/oxide-code/pull/2053), [#2098](https://github.com/hakulab/oxide-code/pull/2098), [#2144](https://github.com/hakulab/oxide-code/pull/2144))

### Changed

#### Guard, Daemon, and Runtime Defaults

- _(guard,ox)_ Auto-enable `ox-plugin-guard` by default with `[file_edits]` (protecting `**/.git/config` in `ask_paths`) and `[auto_classifier]` active out of the box so sessions start in `Auto` mode with zero-prompt workspace edits and sandboxed development commands, preserve Layer 0 `[auto_classifier]` defaults across partial Layer 1 overrides, and degrade to `Manual` mode when `[auto_classifier]` is disabled while keeping `[file_edits]` active ([#2121](https://github.com/hakulab/oxide-code/pull/2121))
- _(daemon,ox)_ Default `[daemon].enabled` to `"auto"` with backward compatibility for `true` and `false`, routing local interactive `ox` / `ox chat` and `ox run` invocations through `ox daemon` automatically while staying standalone in CI environments, for `ox acp`, with standalone-only flags, or when `--no-daemon` / `OX_NO_DAEMON=1` is set ([#2043](https://github.com/hakulab/oxide-code/pull/2043))
- _(session,tui,daemon)_ Differentiate `/quit` from `/detach` in daemon mode via `session/close` with `ifLastClient: true`, closing the session when you are the sole attached client and detaching with a remaining-client notice when other clients remain attached, while `/detach`, observers, and `SIGTERM` detach without closing ([#2078](https://github.com/hakulab/oxide-code/pull/2078))
- _(workspace,doctor,session)_ Parallelize strict plugin startup, `prompt/sections` collection, and `ox doctor` plugin probing while preserving config order, and offload blocking `SessionStore` SQLite operations off Tokio async worker threads ([#2097](https://github.com/hakulab/oxide-code/pull/2097), [#2100](https://github.com/hakulab/oxide-code/pull/2100), [#2102](https://github.com/hakulab/oxide-code/pull/2102))
- _(tools)_ Omit `invoke_subagent` from the tool registry when no `subagent.profiles` are configured ([#2079](https://github.com/hakulab/oxide-code/pull/2079))

#### Interactive TUI and CLI

- _(tui,ox)_ Replace the raw stderr `[y/N]` workspace trust prompt with a themed TUI confirmation modal shared by standalone and daemon-backed `ox chat` sessions, defaulting to `Continue untrusted` and persisting approval only on explicit trust ([#2044](https://github.com/hakulab/oxide-code/pull/2044), [#2047](https://github.com/hakulab/oxide-code/pull/2047))

- _(tui)_ Refine transcript scrolling, tool arguments, and permission modals:

  - Route mouse wheel scrolling over non-scrollable main-screen chrome to the active transcript and center the jump-to-bottom pill on the stationary system status row ([#2137](https://github.com/hakulab/oxide-code/pull/2137), [#2139](https://github.com/hakulab/oxide-code/pull/2139))
  - Format expanded JSON tool-call arguments as structured key-value fields with indented multiline strings, and format permission modal arguments and compact `/<skill>` prompts concisely ([#2080](https://github.com/hakulab/oxide-code/pull/2080), [#2139](https://github.com/hakulab/oxide-code/pull/2139), [#2141](https://github.com/hakulab/oxide-code/pull/2141))
  - Make overflowing permission modals scrollable with a capped height, pinned context header, proportional right-border scrollbar, `j` / `k` navigation, and a `Waiting for approval...` indicator ([#2139](https://github.com/hakulab/oxide-code/pull/2139))

- _(cli,daemon)_ Accept `--config` (`OX_CONFIG`) as a global CLI flag across subcommands, make `ox attach [session-id]` auto-attach when one live daemon session exists or list candidates when multiple are running, and format `ox daemon status` with human-readable uptime and `~`-abbreviated `cwd` ([#2082](https://github.com/hakulab/oxide-code/pull/2082))

#### Nix and Documentation

- _(nix)_ Unify `ox` wrapper assembly across the flake and Home Manager via `lib.mkOx`, scoping `ox-plugin-*` binaries to the wrapped `ox` `PATH` (removing them from `$out/bin/` and global `home.packages`) and scoping Home Manager bundled resource packages to wrapped `XDG_DATA_DIRS` (removing `$XDG_DATA_HOME/ox/packages/` symlinks) ([#2144](https://github.com/hakulab/oxide-code/pull/2144))
- _(docs)_ Extract `docs/reference/core/daemon.md`, update getting-started, session, Nix, and plugin configuration docs for auto daemon mode, OpenAI OAuth, and `lib.mkOx`, and refresh `v0.4.0` performance benchmarks in `docs/reference/core/performance.md` and `docs/assets/social-preview.svg` ([#2051](https://github.com/hakulab/oxide-code/pull/2051), [#2114](https://github.com/hakulab/oxide-code/pull/2114), [#2144](https://github.com/hakulab/oxide-code/pull/2144))

### Fixed

#### Daemon, ACP, and Lifecycle

- _(daemon,jsonrpc,acp)_ Harden daemon lifecycle, attach sync, and isolation:

  - Unlink the daemon Unix socket immediately on shutdown while retaining the companion `.lock` file to eliminate the macOS `posix_spawn` reconnect race, wait for foreground cleanup and PID exit on `ox daemon stop`, replace blocking client writes with non-blocking fanout and full-channel eviction, release leases after `SessionEnd` hooks, and exit `ox acp --daemon` promptly when the daemon closes ([#2038](https://github.com/hakulab/oxide-code/pull/2038), [#2088](https://github.com/hakulab/oxide-code/pull/2088), [#2112](https://github.com/hakulab/oxide-code/pull/2112), [#2132](https://github.com/hakulab/oxide-code/pull/2132))
  - Pass through unspecified read-only tools in daemon sessions without prompting, replay cached `available_commands_update` and current `usage_update` directly to attaching clients without duplicate broadcasts, wake idle daemon sessions on incoming peer mail without triggering `UserPromptSubmit` hooks or user-intent attribution, emit daemon `turn_complete` updates to finalize out-of-band turns, and report only session-attached clients in `ox daemon status` ([#2124](https://github.com/hakulab/oxide-code/pull/2124), [#2142](https://github.com/hakulab/oxide-code/pull/2142))
  - Close non-detached `ox run --daemon` sessions on all exit paths, detect `OX_CONFIG` mismatches via `daemon/status`, enforce deny-only `untrusted` boundaries even against `--trust` daemons, re-resolve per-`cwd` workspace config in standalone `ox acp`, and dynamically advertise late-attaching client capabilities ([#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2081](https://github.com/hakulab/oxide-code/pull/2081), [#2112](https://github.com/hakulab/oxide-code/pull/2112))

#### Interactive TUI, Statusline, and Stats

- _(acp,tui,daemon)_ Fix daemon TUI steering, replay, and session parity:

  - Sync daemon pending steering queues across clients via `steering_queue_update` and `_session/steering` so `Up` recall and `Ctrl+Enter` promotion work in daemon TUI sessions, preserve rich content blocks and background notification display metadata across steering injection and history replay, coalesce multi-block replayed user messages in order, and prevent read-only observers from restoring steering into their composer ([#2140](https://github.com/hakulab/oxide-code/pull/2140))
  - Sync permission classifier capability from daemon `modes.availableModes` and `configOptions` for reliable `AUTO` mode switching, populate `/model` from daemon-advertised options with fail-fast handshake errors, enable `/doctor` in daemon chat and `ox attach`, preserve authoritative daemon `/compact` summaries, and send `session/cancel` on `Ctrl+C` for re-attached active turns ([#2080](https://github.com/hakulab/oxide-code/pull/2080), [#2082](https://github.com/hakulab/oxide-code/pull/2082), [#2110](https://github.com/hakulab/oxide-code/pull/2110), [#2122](https://github.com/hakulab/oxide-code/pull/2122))
  - Detach on `/clear` and `/new` under `--no-session`, propagate lazy `session/new` options and `/side` fork bindings, close forked daemon side-chat sessions on `/side close`, replace, clear, quit, or cancelled fork, omit `(0 messages)` from the side-chat fork divider when local history is empty, and handle multi-byte UTF-8 boundaries in plugin view tab lines ([#2110](https://github.com/hakulab/oxide-code/pull/2110), [#2116](https://github.com/hakulab/oxide-code/pull/2116))

- _(acp,tui,statusline)_ Propagate active and per-option model display names and `contextWindow` over ACP `configOptions` `_meta`, backfill inherited subagent display names from the model catalog, clear stale display names when switching to uncataloged models, deduplicate provider suffixes in `/model` picker and ACP model descriptions, and render an empty circle (`○`) at `0k` and a half-full circle (`◑`) when token usage is non-zero in `ox-plugin-statusline` when the context window is unknown ([#2138](https://github.com/hakulab/oxide-code/pull/2138), [#2141](https://github.com/hakulab/oxide-code/pull/2141))

- _(tui,stats)_ Decompose unbound `Alt+Ctrl+<char>` events into `Esc` followed by `Ctrl+<char>` on legacy terminals while preserving explicit `Ctrl+Alt` bindings, skip illegal XML 1.0 control characters in `ox-tui-svg` exports, and cap `/stats` 24-week heatmaps at 24 columns so weekday rows align flush-left starting on Monday ([#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2085](https://github.com/hakulab/oxide-code/pull/2085), [#2141](https://github.com/hakulab/oxide-code/pull/2141))

#### Core, Sessions, and Plugins

- _(core)_ Harden long-running autonomous sessions with unified `BackoffPolicy` retries (raising default provider `max_retries` to `8` with jittered backoff up to `60s`, honoring `Retry-After` up to `120s`, and enforcing a `180s` per-chunk stream idle read timeout), recover auto-compaction from transient failures after a 60s cooldown (raising default `[compaction].max_attempts` to `5` and max retry backoff to `30s`), allow up to 5 consecutive plugin restarts with a `60s` healthy-uptime counter reset, and raise the Anthropic fallback output token limit to `32768` ([#2120](https://github.com/hakulab/oxide-code/pull/2120))

- _(goal,plugins,daemon)_ Harden autonomous goal loops and long-running plugin defaults:

  - Enqueue multi-round `/goal` continuations via `host/enqueue_prompt` (`steer_if_busy: false`) to avoid tripping `max_stop_blocks`, retry transient verifier errors with exponential backoff in `ox-plugin-goal`, forward plugin command descriptions as Markdown overlay titles across daemon `_session/invoke_plugin_command` responses, remove the duplicate `Goal Status` heading in `/goal status`, and freeze elapsed time on terminal states ([#2119](https://github.com/hakulab/oxide-code/pull/2119), [#2141](https://github.com/hakulab/oxide-code/pull/2141))
  - Raise `[daemon].idle_timeout_secs` default to `1800`, `detached_permission_timeout_secs` to `0` (indefinite park), and workspace plugin pool idle TTL to 15 minutes, and tune `ox-plugin-tools`, `ox-plugin-guard`, `ox-plugin-mcp`, and `ox-plugin-schedule` defaults for long-running sessions ([#2119](https://github.com/hakulab/oxide-code/pull/2119))

- _(session)_ Migrate the `archived_at` column and index on existing `sessions.db` databases with read-only legacy compatibility, and materialize effective `archived_at` onto direct children before deleting or pruning archived parent sessions ([#2079](https://github.com/hakulab/oxide-code/pull/2079), [#2112](https://github.com/hakulab/oxide-code/pull/2112))

- _(core,plugins)_ Reject invalid path, query, and fragment characters in Gemini model identifiers, prevent disconnecting plugins from clearing replacement state during `/plugins reload`, preserve subagent promotion event ordering, and terminate adopted child processes cleanly on cancellation in `ox-plugin-tools` ([#2038](https://github.com/hakulab/oxide-code/pull/2038), [#2040](https://github.com/hakulab/oxide-code/pull/2040), [#2109](https://github.com/hakulab/oxide-code/pull/2109), [#2112](https://github.com/hakulab/oxide-code/pull/2112))

- _(packages,cli)_ Deduplicate bundled packages by name across discovery layers, include provider aliases in auth-required errors, and list available model keys on unknown `-m` / `--model` errors ([#2082](https://github.com/hakulab/oxide-code/pull/2082))

[0.4.0]: https://github.com/hakulab/oxide-code/compare/v0.3.0...v0.4.0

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
