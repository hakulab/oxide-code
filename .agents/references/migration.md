# Common Migration Workflow

Shared references, safety rules, confirmation workflow, and idempotent SQLite session import procedure for all `/migrate-from-*` skills.

## Canonical `ox` References

Before inspecting or translating any configuration, read the current schemas and conventions directly from this repository:

- **Core references**:

  - `docs/reference/core/configuration.md`
  - `docs/reference/core/models.md`
  - `docs/reference/core/system-prompt.md`
  - `docs/reference/core/sessions.md`

- **Extensions and TUI**:

  - `docs/reference/extensions/skills.md`
  - `docs/reference/extensions/subagents.md`
  - `docs/reference/extensions/hooks.md`
  - `docs/reference/tui/statusline.md`

- **Plugins**:

  - `plugins/ox-plugin-guard/README.md`
  - `plugins/ox-plugin-mcp/README.md`

- **Session schema (when importing sessions)**:

  - `crates/ox-core/src/session/schema.rs`
  - `crates/ox-core/src/message.rs`

## Safety and Re-Run Contract

- **Incremental and idempotent re-runs**: Always inspect existing `ox` state first so repeated runs skip unchanged entries, merge new or updated items incrementally, and never clobber existing `ox` customizations:

  - `${XDG_CONFIG_HOME:-~/.config}/ox/`
  - `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db`
  - `.ox/`
  - `.agents/skills/`
  - `AGENTS.md`

- **Secret safety**: Never print API keys, tokens, or credentials from any file, and never write secret values in plaintext. Preserve `api_key_file`, `auth_command`, or environment variable references.

## Shared Workflow

1. **Inspect existing `ox` state first** using the paths listed in the re-run contract above.

2. **Scan source artifacts** from the paths listed in the harness skill, following the secret-safety rules above.

3. **Ask brief preference questions** when any choice is ambiguous (along with any harness-specific questions):

   - **Migration scope**:

     - User-global (`$XDG_CONFIG_HOME/ox/`)
     - Current or specified project (`.ox/`, `.agents/skills/`, `AGENTS.md`)
     - Both

   - **File reuse**: Copy or symlink reusable instruction and skill files.

   - **Session history**: Whether to import historical sessions into `sessions.db`.

   - **Conflict handling** for existing `ox` files:

     - Merge into existing files
     - Keep existing files unchanged
     - Write new entries into `config.d/*.toml`

4. **Present a concise, human-readable migration plan** grouped under clear headings:

   - **Create**: new `ox` configs, skills, profiles, hooks, guard rules, or MCP files.
   - **Update incrementally**: existing `ox` files or sessions receiving net-new entries.
   - **Skip**: already-migrated or unchanged items.
   - **Currently unsupported**: unmapped source features with their tracking issues on `hakulab/oxide-code`, noting that the user can re-run the `/migrate-from-*` skill after future `ox` releases.

   Never dump raw full diffs before confirmation. Wait for explicit user confirmation before writing any file or modifying `sessions.db`.

5. **Apply the confirmed migration** using the harness-specific mappings, writing read-only `ox` TOML (`config.toml` or `config.d/*.toml`) and keeping credentials referenced via `api_key_file`, `auth_command`, or environment variables.

6. **Import sessions idempotently (if requested)**:

   - Run `ox sessions list` first if `${XDG_DATA_HOME:-~/.local/share}/ox/sessions.db` does not exist so `ox` initializes the database.

   - Verify `PRAGMA user_version` matches `CURRENT_SCHEMA_VERSION` in `crates/ox-core/src/session/schema.rs`.

   - Map source messages to `ContentBlock` JSON per `crates/ox-core/src/message.rs`.

   - Assign deterministic `sessions.id` values using the harness prefix (`<harness>-<source-id>` or `<harness>-<short-sha256>`).

   - Before modifying an existing `sessions.id`, run `ox sessions live --json` and confirm no active `ox` session is open on that target session ID. Because `ox sessions live` does not cover every client (such as ACP), also confirm with the user that all `ox` clients (TUI, headless, and ACP) using the target session are closed.

   - Import inside `BEGIN IMMEDIATE` transactions. Never use `INSERT OR REPLACE`, because deleting and re-inserting the `sessions` row triggers `ON DELETE SET NULL` on forked children's `parent_session_id` and `ON DELETE CASCADE` on `compactions` under `PRAGMA foreign_keys = ON`. Never delete or overwrite existing `messages` rows in place, because doing so erases local `ox` turns and invalidates `compactions.up_to_seq` boundaries read by `load_active_messages` in `crates/ox-core/src/session.rs`.

   - On re-import of an existing `sessions.id`, compare stored `messages` (`ORDER BY seq ASC`) against the mapped source messages before writing:

     - If every stored message matches the corresponding prefix of the source transcript (`role` and `content`) and the source has additional trailing messages, check whether the stored `sessions.updated_at` is newer than expected or the session may have been rewound locally, and ask for user confirmation before appending in that case. When appending, insert only the new suffix starting at the next `seq`, bump `sessions.updated_at`, fill only missing `sessions` metadata fields, and preserve existing local `title`, `working_dir`, and `archived_at` values.
     - If the source transcript is identical to or a prefix of the stored messages, skip the session without modifying `messages`.
     - If any prefix message differs (for example after continuing or rewinding the session locally in `ox`), leave the existing session untouched, derive a stable alternate ID from the source session ID, the divergence `seq`, and a short digest of the first differing source message (such as `<harness>-<source-id>-div-<seq>-<digest>`), and apply the same prefix check to that alternate session so subsequent source growth appends cleanly without creating duplicate sessions or colliding on repeated divergences at the same `seq`.

   - Enforce `0o700` permissions on the data directory and `0o600` on `sessions.db`.

7. **Verify** and report the final summary to the user:

   - Check generated TOML and frontmatter syntax.
   - Confirm no secret values were written in plaintext.
   - Run `ox sessions list` if sessions were imported.
