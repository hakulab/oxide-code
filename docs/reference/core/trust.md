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
- **Model catalog overrides**: Project-local model definitions in `.ox/models.toml` (see [Models]).
- **Guard rules**: `.ox/guard.toml` discovered for `ox-plugin-guard` auto-enablement (see [Guard Plugin]).
- **MCP server configs**: `.ox/mcp.toml` and `.ox/mcp.json` discovered for `ox-plugin-mcp` auto-enablement (see [MCP Plugin]).

## Trusting and Revoking a Workspace

- **First-launch interactive prompt**: When `ox chat` opens an untrusted repository on an interactive terminal, it prompts once (`[y/N]`) before loading project-local resources and saves an approved root to `$XDG_STATE_HOME/ox/trusted.toml`.
- **Non-interactive fail-closed default**: Non-interactive commands (`ox run`, `ox acp`, `ox doctor`) and non-TTY sessions never prompt and treat untrusted workspaces as untrusted unless `--trust` is passed for that run or the root is already listed in `trusted.toml`.
- **Revoking trust**: Remove the repository's path from `trusted_roots` in `$XDG_STATE_HOME/ox/trusted.toml`.

## Storage Location

`TrustStore::load_default` reads and writes a TOML file at `$XDG_STATE_HOME/ox/trusted.toml`. Callers and tests can override the path with `TrustStore::load(path)`.

## File Format

`trusted.toml` stores a sorted, deduplicated list of canonicalized project root paths under `trusted_roots`:

```toml
trusted_roots = [
    "/Users/alice/GitHub/oxide-code",
    "/Users/alice/work/service-api",
]
```

| Field           | Type       | Default | Description                                        |
| --------------- | ---------- | ------- | -------------------------------------------------- |
| `trusted_roots` | `string[]` | `[]`    | Canonicalized absolute paths of trusted workspaces |

## Behavior

- **Canonicalization**: `TrustStore::is_trusted`, `trust`, and `revoke` resolve symlinks and relative segments with `std::fs::canonicalize`. Revoking a directory that has already been deleted falls back to matching the provided path verbatim so stale entries can still be removed.
- **Atomic writes**: `TrustStore::save` creates missing parent directories, writes the serialized TOML to a sibling temporary file, and atomically renames it into place.
- **Extension gating**: `TrustStore::gate_project` returns `TrustDecision::Allowed` or `TrustDecision::Untrusted`, and `TrustStore::guard_project` runs a closure only when the project root is trusted.
- **CLI override**: Passing `--trust` to `ox chat`, `ox acp`, `ox run`, or `ox doctor` trusts the current workspace for that invocation without modifying `trusted.toml`. See [CLI].
- **Tool execution permissions**: Workspace trust gates project-local configuration discovery, while per-call tool authorization is handled separately by the stateless unified permission gate (see [Permissions]).

[CLI]: cli.md
[Configuration]: configuration.md#profiles
[Guard Plugin]: ../../../plugins/ox-plugin-guard/README.md
[MCP Plugin]: ../../../plugins/ox-plugin-mcp/README.md
[Models]: models.md
[Permissions]: permissions.md
[Plugin Methods]: ../plugins/methods.md
[Skills]: ../extensions/skills.md
[Subagents]: ../extensions/subagents.md
[System Prompt]: system-prompt.md
