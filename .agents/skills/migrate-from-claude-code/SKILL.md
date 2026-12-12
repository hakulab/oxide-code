---
name: migrate-from-claude-code
description: >-
  Scan local Claude Code configs, rules, skills, commands, agents, hooks, MCP servers, and
  sessions, then migrate supported items into oxide-code incrementally after user confirmation.
user-invocable: true
---

# Migrate from Claude Code

Migrate a user's Claude Code setup (`~/.claude/`, `~/.claude.json`, and project-local `.claude/` / `CLAUDE.md` / `.mcp.json`) into `oxide-code` (`ox`) safely and incrementally.

## Read Canonical References First

Before inspecting or translating any configuration, read the current schemas and conventions directly from this repository:

- `docs/guides/migrating/from-claude-code.md`
- `docs/reference/core/configuration.md`
- `docs/reference/core/models.md`
- `docs/reference/core/system-prompt.md`
- `docs/reference/core/sessions.md`
- `docs/reference/extensions/skills.md`
- `docs/reference/extensions/subagents.md`
- `docs/reference/extensions/hooks.md`
- `docs/reference/extensions/memory.md`
- `docs/reference/tui/statusline.md`
- `plugins/ox-plugin-guard/README.md`
- `plugins/ox-plugin-mcp/README.md`
- When importing sessions: `crates/ox-core/src/session/schema.rs` and `crates/ox-core/src/message.rs`

## Source Paths to Scan

Check both user-global and project-local paths (in the user's target workspace, or the current directory if not specified):

- **User-global**: `~/.claude/settings.json`, `~/.claude/settings.local.json`, `~/.claude/CLAUDE.md`, `~/.claude/rules/*.md`, `~/.claude/skills/<name>/SKILL.md`, `~/.claude/commands/*.md`, `~/.claude/agents/*.md`, `~/.claude.json` (MCP servers and project entries), `~/.claude/projects/<encoded-path>/*.jsonl`, and `~/.claude/projects/<encoded-path>/memory/`
- **Project-local**: `CLAUDE.md`, `.claude/CLAUDE.md`, `CLAUDE.local.md`, `.claude/settings.json`, `.claude/settings.local.json`, `.claude/rules/*.md`, `.claude/skills/<name>/SKILL.md`, `.claude/commands/*.md`, `.claude/agents/*.md`, and `.mcp.json`

## Workflow

1. **Inspect existing `ox` state first**: Check `${XDG_CONFIG_HOME:-~/.config}/ox/`, `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db`, `.ox/`, `.agents/skills/`, and `AGENTS.md`. Detect already-migrated items so repeated runs skip unchanged entries, merge new or updated items incrementally, and never clobber existing `ox` customizations.

2. **Scan Claude Code artifacts**: Inventory providers, model defaults, `CLAUDE.md` instructions, `.claude/rules/*.md`, skills, slash commands, `.claude/agents/*.md`, command hooks, prompt / agent hooks, `.mcp.json` / `~/.claude.json` MCP servers, statusline scripts, `MEMORY.md`, and session transcripts. Never print API keys, tokens, or credentials from any file. Preserve `api_key_file`, `auth_command`, or environment variable references.

3. **Ask brief preference questions** when any choice is ambiguous:

   - Migration scope: user-global (`$XDG_CONFIG_HOME/ox/`), current or specified project (`.ox/`, `.agents/skills/`, `AGENTS.md`), or both.
   - Whether to copy or symlink reusable instruction and skill files.
   - Whether to import historical Claude Code JSONL sessions into `sessions.db`.
   - How to handle conflicts with existing `ox` files (merge, keep existing, or write into `config.d/*.toml`).

4. **Present a concise, human-readable migration plan**: Group findings under clear headings:

   - **Create**: new `ox` configs, skills, profiles, hooks, guard rules, or MCP files.
   - **Update incrementally**: existing `ox` files or sessions receiving net-new entries.
   - **Skip**: already-migrated or unchanged items.
   - **Currently unsupported**: unmapped Claude Code features with tracking issues on `hakulab/oxide-code` (for example, Claude Code plugin / hook compatibility bridge `#1459`, multi-harness memory plugin `#1482`, OS-level sandboxing `#133`, auto-mode permission classifier `#999`, pre-edit file snapshots `#292`, web search / fetch plugins `#309`, and remote MCP OAuth 2.1 `#1494`). Note that the user can re-run `/migrate-from-claude-code` after future `ox` releases.

   Never dump raw full diffs before confirmation. Wait for explicit user confirmation before writing any file or modifying `sessions.db`.

5. **Apply the confirmed migration**:

   - Translate settings and provider transport options into read-only TOML (`config.toml` or `config.d/*.toml`), keeping secrets referenced via `api_key_file`, `auth_command`, or environment variables.
   - Map `CLAUDE.md` to `AGENTS.md`, path-scoped `.claude/rules/*.md` to `SKILL.md` with `on-files` / `on-tools`, `.claude/commands/*.md` to `SKILL.md` with `user-invocable: true`, and `.claude/agents/*.md` to `profiles/<name>.md`.
   - Map shell hooks to `[[hooks]]` (or `hooks/<name>.toml`) with explicit `timeout_ms` and `on_error`, prompt / agent hooks to `guard.toml`, `.mcp.json` (`mcpServers`) to `.ox/mcp.json` or `$XDG_CONFIG_HOME/ox/mcp.json`, and statusline scripts to `[statusline]`.

6. **Import sessions idempotently (if requested)**:

   - Run `ox sessions list` first if `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db` does not exist so `ox` initializes the database.
   - Verify `PRAGMA user_version` matches `CURRENT_SCHEMA_VERSION` in `crates/ox-core/src/session/schema.rs`, and map messages to `ContentBlock` JSON per `crates/ox-core/src/message.rs`.
   - Assign deterministic `sessions.id` values (`claude-code-<source-id>` or `claude-code-<short-sha256>`).
   - Upsert inside `BEGIN IMMEDIATE` transactions using `INSERT ... ON CONFLICT(id) DO UPDATE` (never `INSERT OR REPLACE`, which deletes and re-inserts the row, triggering `ON DELETE SET NULL` on forked children's `parent_session_id` and `ON DELETE CASCADE` on `compactions` under `PRAGMA foreign_keys = ON`), updating `sessions` and replacing `messages` only when source `updated_at` or message count grew.
   - Enforce `0o700` permissions on the data directory and `0o600` on `sessions.db`.

7. **Verify**: Check generated TOML and frontmatter syntax, confirm no secret values were written in plaintext, and run `ox sessions list` if sessions were imported. Report the final summary to the user.
