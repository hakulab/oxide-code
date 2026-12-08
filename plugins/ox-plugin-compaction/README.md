# `ox-plugin-compaction`

Out-of-process conversation compaction plugin for `oxide-code` (`ox`). It handles automatic and manual (`/compact`) summarization over stdio NDJSON-RPC 2.0 by building the compaction prompt and transcript, delegating summarization back to the host via `host/complete`, and returning a wrapped `<compaction-summary>` payload.

`ox` auto-enables `ox-plugin-compaction` under `name = "compaction"` whenever the binary is available beside `ox` or on `PATH`.

## Building

Build the binary with Cargo or Nix:

```bash
cargo build --release -p ox-plugin-compaction
nix build .#ox-plugin-compaction
```

## Runtime and Configuration

`ox-plugin-compaction` accepts no CLI flags and reads no environment variables. It runs a pure stdio NDJSON-RPC 2.0 server loop until `shutdown` or EOF.

Configure it under `[[plugins]]` in `config.toml` without repeating `command`:

```toml
[[plugins]]
name = "compaction"
config = { max_tokens = 2048 }
```

Supported `[[plugins]].config` field:

| Field        | Type      | Default | Description                                                      |
| ------------ | --------- | ------- | ---------------------------------------------------------------- |
| `max_tokens` | `integer` | None    | Optional maximum completion tokens forwarded in `host/complete`. |

## JSON-RPC Methods

| Method               | Direction     | Description                                                                                           |
| -------------------- | ------------- | ----------------------------------------------------------------------------------------------------- |
| `initialize`         | Host → Plugin | Reads optional `config.max_tokens` and returns a manifest advertising `"compaction": true`.           |
| `compaction/compact` | Host → Plugin | Resolves the system prompt, formats the transcript, calls `host/complete`, and returns `{ summary }`. |
| `host/complete`      | Plugin → Host | Requests a one-shot completion with `{ prompt, system, max_tokens }`.                                 |
| `shutdown`           | Host → Plugin | Replies `{}` and exits cleanly.                                                                       |

## Summarization Pipeline

- **Prompt resolution**: Resolves the compaction system prompt in precedence order: `<cwd>/.ox/prompts/compact.md`, `prompt_file` (relative paths resolve against `cwd`), non-empty `prompt_override`, and the default initial or incremental template (selected when `previous_summary` is present). Custom templates expand `{{default}}`, `{{cwd}}`, and `{{model}}`, and `\{{name}}` renders a literal `{{name}}`.
- **Tool-output budgeting**: Allocates a `64,000`-character shared budget across all `ToolResult` blocks using fair water-filling allocation so short outputs stay intact and oversized outputs truncate with `\n[truncated]`.
- **File tracking and framing**: Extracts modified paths from `write`, `edit`, `multi_edit`, `patch`, and `apply_patch` tool calls and read paths from `read`, `view`, and `read_file` tool calls, merges them with prior summary file lists, omits modified paths from `<read-files>`, appends `<modified-files>`, `<read-files>`, and any non-empty `active_skills` block, and wraps the result in `<compaction-summary>...</compaction-summary>`.

## Documentation

- [Compaction Reference](../../docs/reference/core/compaction.md)
- [Plugin Protocol](../../docs/reference/extensions/plugin-protocol.md)
