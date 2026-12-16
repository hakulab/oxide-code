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

## Shared Workflow and References

- Follow the shared workflow, canonical `ox` references, secret-safety rules, confirmation plan format, and idempotent session import procedure in [migration.md](../../references/migration.md).

- Read the Codex migration guide before scanning or translating: `docs/guides/migrating/from-codex.md`.

## Source Paths to Scan

Check both user-global and project-local paths (in the user's target workspace, or the current directory if not specified):

- **User-global**:

  - `${CODEX_HOME:-~/.codex}/config.toml`
  - `${CODEX_HOME:-~/.codex}/AGENTS.md`
  - `${CODEX_HOME:-~/.codex}/AGENTS.override.md`
  - `${CODEX_HOME:-~/.codex}/skills/<name>/SKILL.md`
  - `${CODEX_HOME:-~/.codex}/prompts/*.md`
  - `${CODEX_HOME:-~/.codex}/hooks.json`
  - `${CODEX_HOME:-~/.codex}/sessions/**/*.jsonl`
  - `${CODEX_HOME:-~/.codex}/archived_sessions/**/*.jsonl`

- **Project-local**:

  - `.codex/config.toml`
  - `AGENTS.md`
  - `AGENTS.override.md`
  - `.codex/skills/<name>/SKILL.md`
  - `.agents/skills/<name>/SKILL.md`

## Codex Mappings

- **Settings, providers, and profiles**:

  - Translate Codex provider, model, reasoning-effort, and `[profiles.<name>]` definitions into read-only `ox` TOML (`config.toml` or `config.d/*.toml`).
  - Strip Codex runtime trust entries (`[projects.*]`) because `ox` stores workspace trust separately in `$XDG_STATE_HOME/ox/trusted.toml`.

- **Instructions, prompts, hooks, and MCP**:

  - Keep `AGENTS.md` layers intact.
  - Translate `AGENTS.override.md` into `.ox/prompts/instructions.md` or `$XDG_CONFIG_HOME/ox/prompts/instructions.md` when override semantics are needed.
  - Map Codex custom prompts to `SKILL.md` with `user-invocable: true`.
  - Map hooks to `[[hooks]]` with explicit `timeout_ms` and `on_error` (and configure `[auto_classifier]` in `guard.toml` for Auto-mode permission classification).
  - Map `[mcp_servers.*]` to `mcp.toml`.

- **Sessions**:

  - Source stores: `${CODEX_HOME:-~/.codex}/sessions/**/*.jsonl` and `${CODEX_HOME:-~/.codex}/archived_sessions/**/*.jsonl`
  - Deterministic `sessions.id`: `codex-<source-id>` or `codex-<short-sha256>`

## Currently Unsupported

Include unmapped Codex features with their tracking issues on `hakulab/oxide-code` in the migration plan, and note that the user can re-run `/migrate-from-codex` after future `ox` releases:

- OS-level Seatbelt / Landlock sandboxing (`#133`)
- Pre-edit file snapshots (`#292`)
- Config migrator and compatibility plugins (`#1461`)
- Remote MCP OAuth 2.1 (`#1494`)
