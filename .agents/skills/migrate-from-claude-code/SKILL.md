---
name: migrate-from-claude-code
description: >-
  Scan local Claude Code configs, rules, skills, commands, agents, hooks, MCP servers, and
  sessions, then migrate supported items into oxide-code incrementally after user confirmation.
user-invocable: true
---

# Migrate from Claude Code

Migrate a user's Claude Code setup (`~/.claude/`, `~/.claude.json`, and project-local `.claude/` / `CLAUDE.md` / `.mcp.json`) into `oxide-code` (`ox`) safely and incrementally.

## Shared Workflow and References

- Follow the shared workflow, canonical `ox` references, secret-safety rules, confirmation plan format, and idempotent session import procedure in [migration.md](../../references/migration.md).

- Read the Claude Code migration guide before scanning or translating: `docs/guides/migrating/from-claude-code.md`.

## Source Paths to Scan

Check both user-global and project-local paths (in the user's target workspace, or the current directory if not specified):

- **User-global**:

  - `~/.claude/settings.json`
  - `~/.claude/settings.local.json`
  - `~/.claude/CLAUDE.md`
  - `~/.claude/rules/*.md`
  - `~/.claude/skills/<name>/SKILL.md`
  - `~/.claude/commands/*.md`
  - `~/.claude/agents/*.md`
  - `~/.claude.json` (MCP servers and project entries)
  - `~/.claude/projects/<encoded-path>/*.jsonl`
  - `~/.claude/projects/<encoded-path>/memory/`

- **Project-local**:

  - `CLAUDE.md`
  - `.claude/CLAUDE.md`
  - `CLAUDE.local.md`
  - `.claude/settings.json`
  - `.claude/settings.local.json`
  - `.claude/rules/*.md`
  - `.claude/skills/<name>/SKILL.md`
  - `.claude/commands/*.md`
  - `.claude/agents/*.md`
  - `.mcp.json`

## Claude Code Mappings

- **Settings and providers**: Translate settings and provider transport options into read-only TOML (`config.toml` or `config.d/*.toml`).

- **Instructions, rules, commands, and agents**:

  - Map `CLAUDE.md` to `AGENTS.md`.
  - Map path-scoped `.claude/rules/*.md` to `SKILL.md` with `on-files` / `on-tools`.
  - Map `.claude/commands/*.md` to `SKILL.md` with `user-invocable: true`.
  - Map `.claude/agents/*.md` to `profiles/<name>.md`.

- **Hooks, MCP, and statusline**:

  - Map shell hooks to `[[hooks]]` (or `hooks/<name>.toml`) with explicit `timeout_ms` and `on_error`.
  - Map prompt / agent hooks to `guard.toml` (with optional `[auto_classifier]` for Auto-mode permission classification).
  - Map `.mcp.json` (`mcpServers`) to `.ox/mcp.json` or `$XDG_CONFIG_HOME/ox/mcp.json`.
  - Map statusline scripts to `[statusline]`.

- **Memory**: If `agent-memory` (`hakulab/agent-memory`) is installed, migrate `~/.claude/projects/<encoded-path>/memory/` using its bundled `memory-migrate` skill, or import the memory files directly via the `agent-memory` CLI / MCP tools. Skip cleanly if `agent-memory` is not installed.

- **Sessions**:

  - Source store: `~/.claude/projects/<encoded-path>/*.jsonl`
  - Deterministic `sessions.id`: `claude-code-<source-id>` or `claude-code-<short-sha256>`

## Currently Unsupported

Include unmapped Claude Code features with their tracking issues on `hakulab/oxide-code` in the migration plan, and note that the user can re-run `/migrate-from-claude-code` after future `ox` releases:

- Claude Code plugin / hook compatibility bridge (`#1459`)
- OS-level sandboxing (`#133`)
- Pre-edit file snapshots (`#292`)
- Web search / fetch plugins (`#309`)
- Remote MCP OAuth 2.1 (`#1494`)
