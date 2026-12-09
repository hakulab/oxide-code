# `ox-plugin-compaction`

Out-of-process conversation compaction plugin for `oxide-code` (`ox`). It handles automatic and manual (`/compact`) summarization over stdio NDJSON-RPC 2.0 by formatting the compacted prefix, delegating summarization to `host/complete`, and returning a wrapped `<compaction-summary>` payload. `ox` auto-enables it under `name = "compaction"` whenever the binary is available beside `ox` or on `PATH`.

## Summarization Behavior

- **Tool output budgeting**: Allocates a `64,000`-character shared budget across `ToolResult` bodies in the summarizer transcript using fair water-filling allocation, keeping small outputs intact and truncating oversized outputs with `\n[truncated]`.
- **File tracking (`<modified-files>` and `<read-files>`)**: Extracts modified files (`write`, `edit`, `multi_edit`, `patch`, `apply_patch`) and read files (`read`, `view`, `read_file`) from tool calls in the compacted prefix, merges them with any lists from the prior summary, and omits paths present in `<modified-files>` from `<read-files>`.
- **Incremental merging**: When a leading `<compaction-summary>` is present (`previous_summary`), switches from the initial prompt to an incremental merge prompt so the summary updates across compaction cycles while dropping obsolete details.
- **Summary wrapping**: Wraps the model response with `<modified-files>`, `<read-files>`, and any host-supplied `active_skills` block inside `<compaction-summary>...</compaction-summary>`.

## Prompt Resolution

`ox-plugin-compaction` resolves its system prompt in precedence order (highest to lowest):

1. `<cwd>/.ox/prompts/compact.md`
2. `[compaction].prompt_file` (relative paths resolve against `<cwd>`)
3. `[compaction].prompt`
4. Default initial or incremental template

Custom compaction prompts support [Template Placeholders](../../docs/reference/core/system-prompt.md#template-placeholders) (`{{default}}`, `{{cwd}}`, and `{{model}}`).

## Configuration

`ox-plugin-compaction` accepts no CLI flags and one optional `[[plugins]].config` field (`max_tokens`), which is forwarded in `host/complete` requests:

```toml
[[plugins]]
name = "compaction"
config = { max_tokens = 2048 }
```

## Building

```bash
cargo build --release -p ox-plugin-compaction
nix build '.#ox-plugin-compaction'
```

## Documentation

- [Compaction Reference](../../docs/reference/core/compaction.md)
- [Official Plugins](../../docs/reference/extensions/official-plugins.md)
- [Plugin Protocol](../../docs/reference/extensions/plugin-protocol.md#compactioncompact)
