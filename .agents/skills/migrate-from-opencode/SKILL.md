---
name: migrate-from-opencode
description: >-
  Scan local OpenCode and Oh-My-OpenAgent (OMO) configs, skills, commands, agents, MCP servers,
  and sessions, then migrate supported items into oxide-code incrementally after user confirmation.
user-invocable: true
---

# Migrate from OpenCode

Migrate a user's OpenCode (`${XDG_CONFIG_HOME:-~/.config}/opencode/`, `opencode.json`) and Oh-My-OpenAgent (`OMO`) setup into `oxide-code` (`ox`) safely and incrementally.

## Shared Workflow and References

- Follow the shared workflow, canonical `ox` references, secret-safety rules, confirmation plan format, and idempotent session import procedure in [migration.md](../../references/migration.md).

- Read the OpenCode migration guide before scanning or translating:

  - `docs/guides/migrating/from-opencode.md`

## Source Paths to Scan

Check both user-global and project-local paths (in the user's target workspace, or the current directory if not specified):

- **User-global**:

  - `${XDG_CONFIG_HOME:-~/.config}/opencode/opencode.json`
  - `${XDG_CONFIG_HOME:-~/.config}/opencode/opencode.jsonc`
  - `${XDG_CONFIG_HOME:-~/.config}/opencode/oh-my-opencode.json`
  - `${XDG_CONFIG_HOME:-~/.config}/opencode/oh-my-openagent.json`
  - `${XDG_CONFIG_HOME:-~/.config}/opencode/AGENTS.md`
  - `${XDG_CONFIG_HOME:-~/.config}/opencode/skills/<name>/SKILL.md`
  - `${XDG_CONFIG_HOME:-~/.config}/opencode/commands/*.md`
  - `${XDG_CONFIG_HOME:-~/.config}/opencode/agents/*.md`
  - `${XDG_CONFIG_HOME:-~/.config}/opencode/plugins/`
  - `${XDG_DATA_HOME:-~/.local/share}/opencode/opencode.db`
  - `${XDG_DATA_HOME:-~/.local/share}/opencode/storage/`

- **Project-local**:

  - `opencode.json`
  - `opencode.jsonc`
  - `.opencode/skills/`
  - `.opencode/commands/`
  - `.opencode/agents/`
  - `.opencode/plugins/`
  - `.opencode/oh-my-opencode.json`
  - `.opencode/oh-my-openagent.json`
  - `AGENTS.md`
  - `.agents/skills/<name>/SKILL.md`

## OpenCode / OMO Mappings

- **Extra preference question**: Ask whether to port OMO agent roles into bounded `ox` profiles (`read_only`, `tools`, `max_turns`).

- **Providers and models**: Translate `opencode.json` providers and models into read-only `ox` TOML (`config.toml` or `config.d/*.toml`).

- **Agents, commands, skills, and MCP**:

  - Map custom agents, Plan mode, and selected OMO roles into `[profiles.<name>]` or `profiles/<name>.md` with explicit `read_only`, `tools`, and `max_turns` guardrails.
  - Map custom commands to `SKILL.md` with `user-invocable: true`.
  - Copy or link reusable `AGENTS.md` and `SKILL.md` files.
  - Translate MCP definitions into `mcp.toml`.

- **Sessions**:

  - Source stores: `${XDG_DATA_HOME:-~/.local/share}/opencode/opencode.db` and `${XDG_DATA_HOME:-~/.local/share}/opencode/storage/`
  - Deterministic `sessions.id`: `opencode-<source-id>` or `opencode-<short-sha256>`

## Currently Unsupported

Include unmapped OpenCode / OMO features with their tracking issues on `hakulab/oxide-code` in the migration plan, and note that the user can re-run `/migrate-from-opencode` after future `ox` releases:

- Bun / Effect-TS plugins and compatibility bridges (`#1461`)
- Unified multi-agent / teammate orchestration primitives (`#1474`)
- `models.dev` catalog sync (`#1478`)
- Remote MCP OAuth 2.1 (`#1494`)
- Web search / fetch plugins (`#309`)
- Web / desktop GUI frontend (`#1174`)
