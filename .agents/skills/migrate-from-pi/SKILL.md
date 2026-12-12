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

## Shared Workflow and References

- Follow the shared workflow, canonical `ox` references, secret-safety rules, confirmation plan format, and idempotent session import procedure in [migration.md](../../references/migration.md).

- Read the Pi / OMP migration guide before scanning or translating:

  - `docs/guides/migrating/from-pi.md`

## Source Paths to Scan

Check both user-global and project-local paths (in the user's target workspace, or the current directory if not specified):

- **User-global (Pi)**:

  - `~/.pi/agent/settings.json`
  - `~/.pi/agent/models.json`
  - `~/.pi/agent/AGENTS.md`
  - `~/.pi/agent/SYSTEM.md`
  - `~/.pi/agent/APPEND_SYSTEM.md`
  - `~/.pi/agent/skills/<name>/SKILL.md`
  - `~/.pi/agent/prompts/*.md`
  - `~/.pi/agent/extensions/`
  - `~/.pi/agent/sessions/**/*.jsonl`

- **User-global (OMP)**:

  - `~/.omp/agent/config.yml`
  - `~/.omp/agent/settings.json`
  - `~/.omp/agent/models.json`
  - `~/.omp/agent/AGENTS.md`
  - `~/.omp/agent/SYSTEM.md`
  - `~/.omp/agent/skills/<name>/SKILL.md`
  - `~/.omp/agent/prompts/*.md`
  - `~/.omp/agent/mcp.json`
  - `~/.omp/agent/extensions/`
  - `~/.omp/agent/sessions/`

- **Project-local**:

  - `.pi/`
  - `.omp/`
  - `AGENTS.md`
  - `.agents/skills/<name>/SKILL.md`

## Pi / OMP Mappings

- **Extra preference question**: Ask which source installation to migrate if both `~/.pi/` and `~/.omp/` exist.

- **Providers, models, and packages**: Translate provider, model, and package paths into read-only `ox` TOML (`config.toml`, `config.d/*.toml`, or `models.toml`) and `package_roots`.

- **Prompts, skills, and MCP**:

  - Map `SYSTEM.md` and `APPEND_SYSTEM.md` into `.ox/prompts/instructions.md` or `$XDG_CONFIG_HOME/ox/prompts/instructions.md` using `{{default}}`, `{{cwd}}`, and `{{model}}` placeholders as appropriate.
  - Map Pi / OMP prompt templates to `SKILL.md` with `user-invocable: true`.
  - Copy or link reusable `AGENTS.md` and `SKILL.md` files.
  - Convert OMP `mcp.json` into `mcp.json` or `mcp.toml`.

- **Sessions**:

  - Source stores: `~/.pi/agent/sessions/**/*.jsonl` and `~/.omp/agent/sessions/`
  - Deterministic `sessions.id`: `pi-<source-id>` or `pi-<short-sha256>`

## Currently Unsupported

Include unmapped Pi / OMP features with their tracking issues on `hakulab/oxide-code` in the migration plan, and note that the user can re-run `/migrate-from-pi` after future `ox` releases:

- Official Pi / OMP TypeScript extension bridge plugin (`#1460`)
- Config migrator and compatibility plugins (`#1461`)
- External model catalog sync (`#1478`)
- Multi-harness memory plugin (`#1482`)
- Web search / fetch plugins (`#309`)
