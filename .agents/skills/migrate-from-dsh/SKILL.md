---
name: migrate-from-dsh
description: >-
  Scan local DeepSeek Harness (DSH) configs, provider relays, skills, hooks, MCP servers, and
  sessions, then migrate supported items into oxide-code incrementally after user confirmation.
user-invocable: true
---

# Migrate from DeepSeek Harness (DSH)

Migrate a user's DeepSeek Harness (`DSH`) configuration, provider relays, skills, hooks, MCP servers, and sessions into `oxide-code` (`ox`) safely and incrementally.

## Read Canonical References First

Before inspecting or translating any configuration, read the current schemas and conventions directly from this repository:

- `docs/guides/migrating/from-dsh.md`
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

- **User-global**: `${XDG_CONFIG_HOME:-~/.config}/deepseek-harness/`, `~/.dsh/`, `~/Library/Application Support/deepseek-harness/` (macOS), including `cordis.patch.yml`, `config.yml`, `settings.json`, provider relay configs, user skills, MCP server configs, and local session stores under `${XDG_DATA_HOME:-~/.local/share}/deepseek-harness/` or `~/Library/Application Support/deepseek-harness/`
- **Project-local**: `.dsh/`, `.deepseek-harness/`, `AGENTS.md`, and `.agents/skills/<name>/SKILL.md`

## Workflow

1. **Inspect existing `ox` state first**: Check `${XDG_CONFIG_HOME:-~/.config}/ox/`, `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db`, `.ox/`, `.agents/skills/`, and `AGENTS.md`. Detect already-migrated items so repeated runs skip unchanged entries, merge new or updated items incrementally, and never clobber existing `ox` customizations.

2. **Scan DSH artifacts**: Inventory DeepSeek and OpenAI-compatible relay providers, model selections, workspace instructions, skills, lifecycle hooks, MCP servers, Cordis plugin entries in `cordis.patch.yml`, and local session stores. Never print API keys, tokens, or credentials from any file. Preserve `api_key_file`, `auth_command`, or environment variable references.

3. **Ask brief preference questions** when any choice is ambiguous:

   - Migration scope: user-global (`$XDG_CONFIG_HOME/ox/`), current or specified project (`.ox/`, `.agents/skills/`, `AGENTS.md`), or both.
   - Whether to copy or symlink reusable `AGENTS.md` and `SKILL.md` files.
   - Whether to import historical DSH sessions into `sessions.db`.
   - How to handle conflicts with existing `ox` files (merge, keep existing, or write into `config.d/*.toml`).

4. **Present a concise, human-readable migration plan**: Group findings under clear headings:

   - **Create**: new `ox` configs, skills, hooks, or MCP files.
   - **Update incrementally**: existing `ox` files or sessions receiving net-new entries.
   - **Skip**: already-migrated or unchanged items.
   - **Currently unsupported**: unmapped DSH features with tracking issues on `hakulab/oxide-code` (for example, desktop GUI frontend `#1174`, in-process Cordis plugins and compatibility bridges `#1461`, multi-harness memory plugin `#1482`, OS-level sandboxing `#133`, and remote MCP OAuth 2.1 `#1494`). Note that the user can re-run `/migrate-from-dsh` after future `ox` releases.

   Never dump raw full diffs before confirmation. Wait for explicit user confirmation before writing any file or modifying `sessions.db`.

5. **Apply the confirmed migration**:

   - Translate DeepSeek and OpenAI-compatible relays into `[providers.<name>]` (`wire = "openai"`) and `[models.<name>]` in read-only `ox` TOML (`config.toml` or `config.d/*.toml`), keeping credentials referenced via `api_key_file`, `auth_command`, or environment variables.
   - Port workspace instructions to `AGENTS.md`, skills to `.agents/skills/<name>/SKILL.md` or `$XDG_CONFIG_HOME/ox/skills/<name>/SKILL.md`, shell hooks to `[[hooks]]` (with explicit `timeout_ms` and `on_error`), and MCP servers to `mcp.toml`.

6. **Import sessions idempotently (if requested)**:

   - Run `ox sessions list` first if `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db` does not exist so `ox` initializes the database.
   - Verify `PRAGMA user_version` matches `CURRENT_SCHEMA_VERSION` in `crates/ox-core/src/session/schema.rs`, and map session messages to `ContentBlock` JSON per `crates/ox-core/src/message.rs`.
   - Assign deterministic `sessions.id` values (`dsh-<source-id>` or `dsh-<short-sha256>`).
   - Upsert inside `BEGIN IMMEDIATE` transactions using `INSERT ... ON CONFLICT(id) DO UPDATE` (never `INSERT OR REPLACE`, which deletes and re-inserts the row, triggering `ON DELETE SET NULL` on forked children's `parent_session_id` and `ON DELETE CASCADE` on `compactions` under `PRAGMA foreign_keys = ON`), updating `sessions` and replacing `messages` only when source `updated_at` or message count grew.
   - Enforce `0o700` permissions on the data directory and `0o600` on `sessions.db`.

7. **Verify**: Check generated TOML and frontmatter syntax, confirm no secret values were written in plaintext, and run `ox sessions list` if sessions were imported. Report the final summary to the user.
