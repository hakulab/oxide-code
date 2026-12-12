---
name: migrate-from-pi
description: >-
  Scan local Pi and Oh-My-Pi (OMP) configs, prompt overrides, skills, prompt templates, packages,
  MCP servers, and sessions, then migrate supported items into oxide-code incrementally after user
  confirmation.
user-invocable: true
---

# Migrate from Pi / OMP

Migrate a user's Pi (`~/.pi/agent/`) or Oh-My-Pi (`~/.omp/agent/`, `OMP`) setup and project-local `.pi/` / `.omp/` files into `oxide-code` (`ox`) safely and incrementally.

## Read Canonical References First

Before inspecting or translating any configuration, read the current schemas and conventions directly from this repository:

- `docs/guides/migrating/from-pi.md`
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

- **User-global (Pi)**: `~/.pi/agent/settings.json`, `~/.pi/agent/models.json`, `~/.pi/agent/AGENTS.md`, `~/.pi/agent/SYSTEM.md`, `~/.pi/agent/APPEND_SYSTEM.md`, `~/.pi/agent/skills/<name>/SKILL.md`, `~/.pi/agent/prompts/*.md`, `~/.pi/agent/extensions/`, and `~/.pi/agent/sessions/**/*.jsonl`
- **User-global (OMP)**: `~/.omp/agent/config.yml`, `~/.omp/agent/settings.json`, `~/.omp/agent/models.json`, `~/.omp/agent/AGENTS.md`, `~/.omp/agent/SYSTEM.md`, `~/.omp/agent/skills/<name>/SKILL.md`, `~/.omp/agent/prompts/*.md`, `~/.omp/agent/mcp.json`, `~/.omp/agent/extensions/`, and `~/.omp/agent/sessions/`
- **Project-local**: `.pi/`, `.omp/`, `AGENTS.md`, and `.agents/skills/<name>/SKILL.md`

## Workflow

1. **Inspect existing `ox` state first**: Check `${XDG_CONFIG_HOME:-~/.config}/ox/`, `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db`, `.ox/`, `.agents/skills/`, and `AGENTS.md`. Detect already-migrated items so repeated runs skip unchanged entries, merge new or updated items incrementally, and never clobber existing `ox` customizations.

2. **Scan Pi and OMP artifacts**: Inventory provider and model definitions, `AGENTS.md`, `SYSTEM.md` / `APPEND_SYSTEM.md` overrides, skills, prompt templates, packages, OMP MCP definitions, TypeScript extensions, and session transcripts. Never print API keys, tokens, or credentials from any file. Preserve `api_key_file`, `auth_command`, or environment variable references.

3. **Ask brief preference questions** when any choice is ambiguous:

   - Which source installation to migrate if both `~/.pi/` and `~/.omp/` exist.
   - Migration scope: user-global (`$XDG_CONFIG_HOME/ox/`), current or specified project (`.ox/`, `.agents/skills/`, `AGENTS.md`), or both.
   - Whether to copy or symlink reusable `AGENTS.md` and `SKILL.md` files.
   - Whether to import historical Pi / OMP sessions into `sessions.db`.
   - How to handle conflicts with existing `ox` files (merge, keep existing, or write into `config.d/*.toml`).

4. **Present a concise, human-readable migration plan**: Group findings under clear headings:

   - **Create**: new `ox` configs, prompt overrides, skills, profiles, `package_roots` entries, or MCP files.
   - **Update incrementally**: existing `ox` files or sessions receiving net-new entries.
   - **Skip**: already-migrated or unchanged items.
   - **Currently unsupported**: unmapped Pi / OMP features with tracking issues on `hakulab/oxide-code` (for example, official Pi / OMP TypeScript extension bridge plugin `#1460`, config migrator and compatibility plugins `#1461`, external model catalog sync `#1478`, multi-harness memory plugin `#1482`, and web search / fetch plugins `#309`). Note that the user can re-run `/migrate-from-pi` after future `ox` releases.

   Never dump raw full diffs before confirmation. Wait for explicit user confirmation before writing any file or modifying `sessions.db`.

5. **Apply the confirmed migration**:

   - Translate provider, model, and package paths into read-only `ox` TOML (`config.toml`, `config.d/*.toml`, or `models.toml`) and `package_roots`, keeping credentials referenced via `api_key_file`, `auth_command`, or environment variables.
   - Map `SYSTEM.md` and `APPEND_SYSTEM.md` into `.ox/prompts/instructions.md` or `$XDG_CONFIG_HOME/ox/prompts/instructions.md` using `{{default}}`, `{{cwd}}`, and `{{model}}` placeholders as appropriate.
   - Map Pi / OMP prompt templates to `SKILL.md` with `user-invocable: true`, copy or link reusable skills, and convert OMP `mcp.json` into `mcp.json` or `mcp.toml`.

6. **Import sessions idempotently (if requested)**:

   - Run `ox sessions list` first if `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db` does not exist so `ox` initializes the database.
   - Verify `PRAGMA user_version` matches `CURRENT_SCHEMA_VERSION` in `crates/ox-core/src/session/schema.rs`, and map session messages to `ContentBlock` JSON per `crates/ox-core/src/message.rs`.
   - Assign deterministic `sessions.id` values (`pi-<source-id>` or `pi-<short-sha256>`).
   - Upsert inside `BEGIN IMMEDIATE` transactions using `INSERT ... ON CONFLICT(id) DO UPDATE` (never `INSERT OR REPLACE`, which deletes and re-inserts the row, triggering `ON DELETE SET NULL` on forked children's `parent_session_id` and `ON DELETE CASCADE` on `compactions` under `PRAGMA foreign_keys = ON`), updating `sessions` and replacing `messages` only when source `updated_at` or message count grew.
   - Enforce `0o700` permissions on the data directory and `0o600` on `sessions.db`.

7. **Verify**: Check generated TOML and frontmatter syntax, confirm no secret values were written in plaintext, and run `ox sessions list` if sessions were imported. Report the final summary to the user.
