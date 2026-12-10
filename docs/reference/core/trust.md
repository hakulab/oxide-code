---
title: Project Trust
description: Per-repository trust approval store guarding project-local workspace resources.
---

Project-local workspace files can alter agent behavior or launch external MCP servers when `ox` opens a repository. The project trust store records user-approved project roots so untrusted repositories cannot load project-local resources automatically.

## Gated Project-Local Resources

When a workspace is untrusted, `ox` skips these project-local resources and uses only global user and package configuration:

- **Skills**: `.agents/skills/` and `.ox/skills/` (see [Skills](../extensions/skills.md)).
- **Local memory**: Memory directories resolved inside the working directory, such as `.ox/memory/` under `memory.mode = "local"` or a relative `[memory].dir` within the workspace (see [Memory](../extensions/memory.md)).
- **System prompt overrides**: Markdown overrides under `.ox/prompts/` (see [System Prompt](system-prompt.md)).
- **Model catalog overrides**: Project-local model definitions in `.ox/models.toml` (see [Models](models.md)).
- **MCP server configs**: `.ox/mcp.toml` and `.ox/mcp.json` discovered for `ox-plugin-mcp` auto-enablement (see [MCP Plugin](https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-mcp/README.md)).

## Storage Location

`TrustStore::load_default` reads and writes a TOML file at:

1. `$XDG_STATE_HOME/ox/trusted.toml` when `XDG_STATE_HOME` is set and non-empty.
2. `~/.local/state/ox/trusted.toml` otherwise.

Callers and tests can override the path with `TrustStore::load(path)`.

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
- **CLI override**: Passing `--trust` to `ox chat`, `ox acp`, or `ox run` trusts the current workspace for that invocation without modifying `trusted.toml`. See [CLI](cli.md).
