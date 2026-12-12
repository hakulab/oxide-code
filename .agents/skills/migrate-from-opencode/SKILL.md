---
name: migrate-from-opencode
description: >-
  Scan local OpenCode and Oh-My-OpenAgent (OMO) configs, skills, commands, agents, MCP servers,
  and sessions, then migrate supported items into oxide-code incrementally after user confirmation.
user-invocable: true
---

# Migrate from OpenCode

Migrate a user's OpenCode (`${XDG_CONFIG_HOME:-~/.config}/opencode/`, `opencode.json`) and Oh-My-OpenAgent (`OMO`) setup into `oxide-code` (`ox`) safely and incrementally.

## Read Canonical References First

Before inspecting or translating any configuration, read the current schemas and conventions directly from this repository:

- `docs/guides/migrating/from-opencode.md`
- `docs/reference/core/configuration.md`
- `docs/reference/core/models.md`
- `docs/reference/core/system-prompt.md`
- `docs/reference/core/sessions.md`
- `docs/reference/extensions/skills.md`
- `docs/reference/extensions/subagents.md`
- `docs/reference/extensions/hooks.md`
- `docs/reference/tui/statusline.md`
- `plugins/ox-plugin-guard/README.md`
- `plugins/ox-plugin-mcp/README.md`
- When importing sessions: `crates/ox-core/src/session/schema.rs` and `crates/ox-core/src/message.rs`

## Source Paths to Scan

Check both user-global and project-local paths (in the user's target workspace, or the current directory if not specified):

- **User-global**: `${XDG_CONFIG_HOME:-~/.config}/opencode/opencode.json`, `${XDG_CONFIG_HOME:-~/.config}/opencode/opencode.jsonc`, `${XDG_CONFIG_HOME:-~/.config}/opencode/oh-my-opencode.json`, `${XDG_CONFIG_HOME:-~/.config}/opencode/oh-my-openagent.json`, `${XDG_CONFIG_HOME:-~/.config}/opencode/AGENTS.md`, `${XDG_CONFIG_HOME:-~/.config}/opencode/skills/<name>/SKILL.md`, `${XDG_CONFIG_HOME:-~/.config}/opencode/commands/*.md`, `${XDG_CONFIG_HOME:-~/.config}/opencode/agents/*.md`, `${XDG_CONFIG_HOME:-~/.config}/opencode/plugins/`, `${XDG_DATA_HOME:-~/.local/share}/opencode/opencode.db`, and `${XDG_DATA_HOME:-~/.local/share}/opencode/storage/`
- **Project-local**: `opencode.json`, `opencode.jsonc`, `.opencode/` (`skills/`, `commands/`, `agents/`, `plugins/`, `oh-my-opencode.json`, `oh-my-openagent.json`), `AGENTS.md`, and `.agents/skills/<name>/SKILL.md`

## Workflow

1. **Inspect existing `ox` state first**: Check `${XDG_CONFIG_HOME:-~/.config}/ox/`, `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db`, `.ox/`, `.agents/skills/`, and `AGENTS.md`. Detect already-migrated items so repeated runs skip unchanged entries, merge new or updated items incrementally, and never clobber existing `ox` customizations.

2. **Scan OpenCode and OMO artifacts**: Inventory provider gateways, models, `AGENTS.md`, skills, custom commands, custom agent / Plan definitions, MCP servers, OMO agent role overrides, Bun / Effect-TS plugins, and OpenCode session storage. Never print API keys, tokens, or credentials from any file. Preserve `api_key_file`, `auth_command`, or environment variable references.

3. **Ask brief preference questions** when any choice is ambiguous:

   - Migration scope: user-global (`$XDG_CONFIG_HOME/ox/`), current or specified project (`.ox/`, `.agents/skills/`, `AGENTS.md`), or both.
   - Whether to copy or symlink reusable `AGENTS.md` and `SKILL.md` files.
   - Whether to port OMO agent roles into bounded `ox` profiles (`read_only`, `tools`, `max_turns`).
   - Whether to import historical OpenCode sessions into `sessions.db`.
   - How to handle conflicts with existing `ox` files (merge, keep existing, or write into `config.d/*.toml`).

4. **Present a concise, human-readable migration plan**: Group findings under clear headings:

   - **Create**: new `ox` configs, skills, profiles, hooks, or MCP files.
   - **Update incrementally**: existing `ox` files or sessions receiving net-new entries.
   - **Skip**: already-migrated or unchanged items.
   - **Currently unsupported**: unmapped OpenCode / OMO features with tracking issues on `hakulab/oxide-code` (for example, Bun / Effect-TS plugins and compatibility bridges `#1461`, unified multi-agent / teammate orchestration primitives `#1474`, `models.dev` catalog sync `#1478`, remote MCP OAuth 2.1 `#1494`, web search / fetch plugins `#309`, and web / desktop GUI frontend `#1174`). Note that the user can re-run `/migrate-from-opencode` after future `ox` releases.

   Never dump raw full diffs before confirmation. Wait for explicit user confirmation before writing any file or modifying `sessions.db`.

5. **Apply the confirmed migration**:

   - Translate `opencode.json` providers and models into read-only `ox` TOML (`config.toml` or `config.d/*.toml`), keeping credentials referenced via `api_key_file`, `auth_command`, or environment variables.
   - Map custom agents, Plan mode, and selected OMO roles into `[profiles.<name>]` or `profiles/<name>.md` with explicit `read_only`, `tools`, and `max_turns` guardrails.
   - Map custom commands to `SKILL.md` with `user-invocable: true`, copy or link skills, and translate MCP definitions into `mcp.toml`.

6. **Import sessions idempotently (if requested)**:

   - Run `ox sessions list` first if `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db` does not exist so `ox` initializes the database.
   - Verify `PRAGMA user_version` matches `CURRENT_SCHEMA_VERSION` in `crates/ox-core/src/session/schema.rs`, and map OpenCode messages to `ContentBlock` JSON per `crates/ox-core/src/message.rs`.
   - Assign deterministic `sessions.id` values (`opencode-<source-id>` or `opencode-<short-sha256>`).
   - Upsert inside `BEGIN IMMEDIATE` transactions using `INSERT ... ON CONFLICT(id) DO UPDATE` (never `INSERT OR REPLACE`, which deletes and re-inserts the row, triggering `ON DELETE SET NULL` on forked children's `parent_session_id` and `ON DELETE CASCADE` on `compactions` under `PRAGMA foreign_keys = ON`), updating `sessions` and replacing `messages` only when source `updated_at` or message count grew.
   - Enforce `0o700` permissions on the data directory and `0o600` on `sessions.db`.

7. **Verify**: Check generated TOML and frontmatter syntax, confirm no secret values were written in plaintext, and run `ox sessions list` if sessions were imported. Report the final summary to the user.
