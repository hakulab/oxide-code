---
name: migrate-from-dsh
description: >-
  Scan local DeepSeek Harness (DSH) configs, provider relays, skills, hooks, MCP servers, and
  sessions, then migrate supported items into oxide-code incrementally after user confirmation.
user-invocable: true
---

# Migrate from DeepSeek Harness (DSH)

Migrate a user's DeepSeek Harness (`DSH`) configuration, provider relays, skills, hooks, MCP servers, and sessions into `oxide-code` (`ox`) safely and incrementally.

## Shared Workflow and References

- Follow the shared workflow, canonical `ox` references, secret-safety rules, confirmation plan format, and idempotent session import procedure in [migration.md](../../references/migration.md).

- Read the DSH migration guide before scanning or translating:

  - `docs/guides/migrating/from-dsh.md`

## Source Paths to Scan

Check both user-global and project-local paths (in the user's target workspace, or the current directory if not specified):

- **User-global config directories** (scan for `cordis.patch.yml`, `config.yml`, `settings.json`, provider relay configs, user skills, and MCP server configs):

  - `${XDG_CONFIG_HOME:-~/.config}/deepseek-harness/`
  - `~/.dsh/`
  - `~/Library/Application Support/deepseek-harness/` (macOS)

- **User-global session stores**:

  - `${XDG_DATA_HOME:-~/.local/share}/deepseek-harness/`
  - `~/Library/Application Support/deepseek-harness/` (macOS)

- **Project-local**:

  - `.dsh/`
  - `.deepseek-harness/`
  - `AGENTS.md`
  - `.agents/skills/<name>/SKILL.md`

## DSH Mappings

- **Providers and models**: Translate DeepSeek and OpenAI-compatible relays into `[providers.<name>]` (`wire = "openai"`) and `[models.<name>]` in read-only `ox` TOML (`config.toml` or `config.d/*.toml`).

- **Instructions, skills, hooks, and MCP**:

  - Port workspace instructions to `AGENTS.md`.
  - Port skills to `.agents/skills/<name>/SKILL.md` or `$XDG_CONFIG_HOME/ox/skills/<name>/SKILL.md`.
  - Map shell hooks to `[[hooks]]` with explicit `timeout_ms` and `on_error`.
  - Map MCP servers to `mcp.toml`.

- **Sessions**:

  - Source stores: `${XDG_DATA_HOME:-~/.local/share}/deepseek-harness/` and `~/Library/Application Support/deepseek-harness/` (macOS)
  - Deterministic `sessions.id`: `dsh-<source-id>` or `dsh-<short-sha256>`

## Currently Unsupported

Include unmapped DSH features with their tracking issues on `hakulab/oxide-code` in the migration plan, and note that the user can re-run `/migrate-from-dsh` after future `ox` releases:

- Desktop GUI frontend (`#1174`)
- In-process Cordis plugins and compatibility bridges (`#1461`)
- Multi-harness memory plugin (`#1482`)
- OS-level sandboxing (`#133`)
- Remote MCP OAuth 2.1 (`#1494`)
