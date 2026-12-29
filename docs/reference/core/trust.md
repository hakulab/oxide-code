---
title: Project Trust
description: Per-repository trust approval store guarding project-local workspace resources.
sidebar:
  order: 7
---

Project-local workspace files can alter agent behavior or launch external MCP servers when `ox` opens a repository. The project trust store records user-approved project roots so untrusted repositories cannot load project-local resources automatically.

## Gated Project-Local Resources

When a workspace is untrusted, `ox` skips these project-local resources and uses only global user and package configuration:

- **Instructions**: Repository-level `AGENTS.md` at the workspace root (see [System Prompt]).
- **Skills**: `.agents/skills/` and `.ox/skills/` (see [Skills]).
- **Agent profiles**: Project-local TOML and Markdown profiles under `.ox/profiles/` (see [Configuration] and [Subagents]).
- **Plugin prompt sections**: Plugins receive `trusted` in `prompt/sections` requests so external plugins can gate workspace-local resources (see [Plugin Methods]).
- **System prompt overrides**: Markdown overrides under `.ox/prompts/` (see [System Prompt]).
- **Compaction prompts**: Project-local `.ox/prompts/compact.md` and relative `[compaction].prompt_file` paths resolved against `cwd` (see [Compaction]).
- **Model catalog overrides**: Project-local model definitions in `.ox/models.toml` (see [Models]).
- **Goal loop configs**: `.ox/goal.toml` discovered as a project overlay for `ox-plugin-goal` (see [Goal Plugin]).
- **Guard rules**: `.ox/guard.toml` discovered as a non-weakening project overlay for `ox-plugin-guard` (see [Guard Plugin]).
- **MCP server configs**: `.ox/mcp.toml` and `.ox/mcp.json` discovered for `ox-plugin-mcp` auto-enablement (see [MCP Plugin]).

## Trusting and Revoking a Workspace

### Interactive Prompt

When `ox chat` opens an untrusted workspace on an interactive terminal and detects any built-in workspace file listed above (excluding external plugin resources and relative `[compaction].prompt_file` paths outside `.ox/prompts/`), both standalone and daemon-backed sessions display a TUI trust confirmation modal before starting the session:

| Choice                         | Effect                                                                                       |
| ------------------------------ | -------------------------------------------------------------------------------------------- |
| `Trust this workspace`         | Saves the canonicalized root to `$XDG_STATE_HOME/ox/trusted.toml` and loads workspace files  |
| `Continue untrusted` (default) | Opens the session with project-local resources disabled and prompts again on the next launch |
| `Quit`                         | Exits without starting a session                                                             |

A daemon started explicitly with `ox daemon start --trust` trusts sessions globally regardless of `trusted.toml` (see [Daemon]), except when an interactive client chooses `Continue untrusted`, which enforces an untrusted session for that client.

### Non-Interactive Default and Revocation

- **Non-interactive fail-closed default**: Non-interactive commands (`ox run`, `ox acp`, `ox doctor`), `ox daemon start` / `ox daemon restart` sessions, and non-TTY sessions never prompt and treat untrusted workspaces as untrusted unless `--trust` is passed or the root is already listed in `trusted.toml`.
- **Revoking trust**: Remove the repository's path from `trusted_roots` in `$XDG_STATE_HOME/ox/trusted.toml`.

## Storage Location

`ox` stores approved workspace roots in `$XDG_STATE_HOME/ox/trusted.toml`.

## File Format

`trusted.toml` stores a sorted, deduplicated list of canonicalized project root paths under `trusted_roots`:

```toml title="trusted.toml"
trusted_roots = [
    "/Users/alice/GitHub/oxide-code",
    "/Users/alice/work/service-api",
]
```

| Field           | Type       | Default | Description                                        |
| --------------- | ---------- | ------- | -------------------------------------------------- |
| `trusted_roots` | `string[]` | `[]`    | Canonicalized absolute paths of trusted workspaces |

## Behavior

- **Canonicalization**: When checking, approving, or revoking a workspace, `ox` resolves symlinks and relative segments to canonical absolute paths. Revoking a directory that has already been deleted falls back to matching the provided path verbatim so stale entries can still be removed.
- **Atomic writes**: Updates create missing parent directories, write the serialized TOML to a sibling temporary file, and atomically rename it into place.
- **Extension gating**: Project-local loaders check trust status before reading workspace files and skip them whenever a workspace is untrusted.
- **Tool execution permissions**: Workspace trust gates project-local configuration discovery, while the unified permission gate handles per-call tool authorization separately (see [Permissions]).

### CLI `--trust` Override

`--trust` never modifies `trusted.toml`. Its effect depends on the invocation mode (see [CLI] and [Daemon]):

| Invocation mode                                                                                             | Effect of `--trust`                                                                                        |
| ----------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| Standalone `ox chat`, `ox run`, or `ox doctor` (falls back to standalone under `[daemon].enabled = "auto"`) | Trusts the current workspace for that invocation only                                                      |
| Standalone `ox acp`, `ox daemon start`, or `ox daemon restart`                                              | Trusts all working directories for sessions created by that server unless a session is opened as untrusted |
| Forced daemon client (`--daemon`, `--detach`, or `enabled = true`)                                          | Rejected so a single client cannot widen trust across the shared daemon                                    |

[CLI]: cli.md
[Compaction]: compaction.md
[Configuration]: configuration.md#profiles
[Daemon]: daemon.md
[Goal Plugin]: ../../../plugins/ox-plugin-goal/README.md
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: models.md
[Permissions]: permissions.md
[Plugin Methods]: ../plugins/methods.md
[Skills]: ../extensions/skills.md
[Subagents]: ../extensions/subagents.md
[System Prompt]: system-prompt.md
