---
title: Compaction Plugin (ox-plugin-compaction)
description: Official conversation compaction plugin delegating initial and incremental summarization to host/complete.
---

`ox-plugin-compaction` is the official conversation compaction plugin for `oxide-code`. It implements `compaction/compact` over the [Plugin Protocol](../extensions/plugin-protocol.md#compactioncompact) by formatting the compacted conversation prefix, delegating summarization to `host/complete`, and returning a wrapped `<compaction-summary>` payload. See [Compaction](../core/compaction.md) for `ox-core`'s triggers, cut-point selection, and session persistence, and the [`ox-plugin-compaction` README](../../../plugins/ox-plugin-compaction/README.md) for crate build commands.

## Summarization Behavior

When `ox-core` invokes `compaction/compact`, `ox-plugin-compaction` runs four steps:

- **Fair tool-output budgeting**: Allocates a `64,000`-character shared budget across `ToolResult` bodies in the summarizer transcript via fair water-filling allocation, keeping small outputs intact and truncating oversized outputs with `\n[truncated]`.
- **File tracking (`<modified-files>` and `<read-files>`)**: Extracts modified files (`write`, `edit`, `multi_edit`, `patch`, `apply_patch`) and read files (`read`, `view`, `read_file`) from `path` or `file_path` tool-call arguments in the compacted prefix, merges them with any prior summary lists, and omits paths present in `<modified-files>` from `<read-files>`.
- **Incremental merge**: When `previous_summary` is present (because an earlier `<compaction-summary>` leads the compacted prefix), switches from the initial compaction template to an incremental merge prompt so the summary updates across cycles while dropping obsolete details.
- **Summary wrapping**: Wraps non-empty model output in `<compaction-summary>...</compaction-summary>` alongside any non-empty `<modified-files>`, `<read-files>`, and `active_skills` blocks forwarded by `ox-core`.

## Prompt Resolution

`ox-plugin-compaction` resolves its summarizer system prompt in precedence order (highest to lowest):

1. `<cwd>/.ox/prompts/compact.md`
2. `[compaction].prompt_file` (relative paths resolve against `<cwd>`)
3. `[compaction].prompt`
4. Default initial or incremental template

Custom compaction prompts support [Template Placeholders](../core/system-prompt.md#template-placeholders) (`{{default}}`, `{{cwd}}`, and `{{model}}`).

## Configuration

`ox` auto-enables `ox-plugin-compaction` under `name = "compaction"` whenever the binary is available beside `ox` or on `PATH`. It accepts one optional `[[plugins]].config` field during `initialize`:

| Field        | Type      | Default                 | Description                                                          |
| ------------ | --------- | ----------------------- | -------------------------------------------------------------------- |
| `max_tokens` | `integer` | None (provider default) | Optional maximum completion token limit forwarded to `host/complete` |

To cap summary length without specifying `command`:

```toml
[[plugins]]
name = "compaction"
config = { max_tokens = 2048 }
```

To opt out of auto-enablement:

```toml
[[plugins]]
name = "compaction"
enabled = false
```

## Protocol Behavior

- **`initialize`**: Reads `config.max_tokens` and returns a `PluginManifest` advertising `"compaction": true`.
- **`compaction/compact`**: Resolves the system prompt, formats the transcript with fair tool-output budgets plus any `hook_guidance` and `focus`, calls `host/complete`, extracts file lists, wraps the summary in `<compaction-summary>...</compaction-summary>`, and returns `{ summary }`.
- **`shutdown`**: Replies `{}` and exits cleanly.
