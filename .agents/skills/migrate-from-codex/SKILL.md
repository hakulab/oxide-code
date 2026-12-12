---
name: migrate-from-codex
description: >-
  Scan local Codex CLI configs, AGENTS.md layers, skills, custom prompts, profiles, hooks, MCP
  servers, and rollout sessions, then migrate supported items into oxide-code incrementally after
  user confirmation.
user-invocable: true
---

# Migrate from Codex

Migrate a user's Codex CLI setup (`${CODEX_HOME:-~/.codex}/` and project-local `.codex/` / `AGENTS.md`) into `oxide-code` (`ox`) safely and incrementally.

## Read Canonical References First

Before inspecting or translating any configuration, read the current schemas and conventions directly from this repository:

- `docs/guides/migrating/from-codex.md`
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

- **User-global**: `${CODEX_HOME:-~/.codex}/config.toml`, `${CODEX_HOME:-~/.codex}/AGENTS.md`, `${CODEX_HOME:-~/.codex}/AGENTS.override.md`, `${CODEX_HOME:-~/.codex}/skills/<name>/SKILL.md`, `${CODEX_HOME:-~/.codex}/prompts/*.md`, `${CODEX_HOME:-~/.codex}/hooks.json`, `${CODEX_HOME:-~/.codex}/sessions/**/*.jsonl`, and `${CODEX_HOME:-~/.codex}/archived_sessions/**/*.jsonl`
- **Project-local**: `.codex/config.toml`, `AGENTS.md`, `AGENTS.override.md`, `.codex/skills/<name>/SKILL.md`, and `.agents/skills/<name>/SKILL.md`

## Workflow

1. **Inspect existing `ox` state first**: Check `${XDG_CONFIG_HOME:-~/.config}/ox/`, `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db`, `.ox/`, `.agents/skills/`, and `AGENTS.md`. Detect already-migrated items so repeated runs skip unchanged entries, merge new or updated items incrementally, and never clobber existing `ox` customizations.

2. **Scan Codex artifacts**: Inventory model providers, default model and reasoning effort, `[profiles.<name>]`, `AGENTS.md` / `AGENTS.override.md`, skills, custom prompts, hooks, `[mcp_servers.*]` entries, and rollout JSONL sessions. Strip Codex runtime trust entries (`[projects.*]`) because `ox` stores workspace trust separately in `$XDG_STATE_HOME/ox/trusted.toml`. Never print API keys, tokens, or credentials from any file. Preserve `api_key_file`, `auth_command`, or environment variable references.

3. **Ask brief preference questions** when any choice is ambiguous:

   - Migration scope: user-global (`$XDG_CONFIG_HOME/ox/`), current or specified project (`.ox/`, `.agents/skills/`, `AGENTS.md`), or both.
   - Whether to copy or symlink reusable `AGENTS.md` and `SKILL.md` files.
   - Whether to import historical Codex rollout JSONL sessions into `sessions.db`.
   - How to handle conflicts with existing `ox` files (merge, keep existing, or write into `config.d/*.toml`).

4. **Present a concise, human-readable migration plan**: Group findings under clear headings:

   - **Create**: new `ox` configs, skills, profiles, hooks, or MCP files.
   - **Update incrementally**: existing `ox` files or sessions receiving net-new entries.
   - **Skip**: already-migrated or unchanged items.
   - **Currently unsupported**: unmapped Codex features with tracking issues on `hakulab/oxide-code` (for example, OS-level Seatbelt / Landlock sandboxing `#133`, pre-edit file snapshots `#292`, auto-mode permission classifier `#999`, config migrator and compatibility plugins `#1461`, and remote MCP OAuth 2.1 `#1494`). Note that the user can re-run `/migrate-from-codex` after future `ox` releases.

   Never dump raw full diffs before confirmation. Wait for explicit user confirmation before writing any file or modifying `sessions.db`.

5. **Apply the confirmed migration**:

   - Translate Codex provider, model, reasoning-effort, and `[profiles.<name>]` definitions into read-only `ox` TOML (`config.toml` or `config.d/*.toml`), keeping credentials referenced via `api_key_file`, `auth_command`, or environment variables.
   - Keep `AGENTS.md` layers intact and translate `AGENTS.override.md` into `.ox/prompts/instructions.md` or `$XDG_CONFIG_HOME/ox/prompts/instructions.md` when override semantics are needed.
   - Map Codex custom prompts to `SKILL.md` with `user-invocable: true`, hooks to `[[hooks]]` (with explicit `timeout_ms` and `on_error`), and `[mcp_servers.*]` to `mcp.toml`.

6. **Import sessions idempotently (if requested)**:

   - Run `ox sessions list` first if `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db` does not exist so `ox` initializes the database.
   - Verify `PRAGMA user_version` matches `CURRENT_SCHEMA_VERSION` in `crates/ox-core/src/session/schema.rs`, and map rollout messages to `ContentBlock` JSON per `crates/ox-core/src/message.rs`.
   - Assign deterministic `sessions.id` values (`codex-<source-id>` or `codex-<short-sha256>`).
   - Upsert inside `BEGIN IMMEDIATE` transactions using `INSERT ... ON CONFLICT(id) DO UPDATE` (never `INSERT OR REPLACE`, which deletes and re-inserts the row, triggering `ON DELETE SET NULL` on forked children's `parent_session_id` and `ON DELETE CASCADE` on `compactions` under `PRAGMA foreign_keys = ON`), updating `sessions` and replacing `messages` only when source `updated_at` or message count grew.
   - Enforce `0o700` permissions on the data directory and `0o600` on `sessions.db`.

7. **Verify**: Check generated TOML and frontmatter syntax, confirm no secret values were written in plaintext, and run `ox sessions list` if sessions were imported. Report the final summary to the user.
