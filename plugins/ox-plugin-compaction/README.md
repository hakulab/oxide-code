# ox-plugin-compaction

`ox-plugin-compaction` is the official conversation compaction plugin for `oxide-code`. It implements `compaction/compact` over the [Plugin Methods] protocol by formatting the compacted conversation prefix, delegating summarization to `host/complete`, and returning a wrapped `<compaction-summary>` payload. See [Compaction] for `ox-core`'s triggers, cut-point selection, and session persistence.

## Building

```bash
cargo build --release -p ox-plugin-compaction
nix build '.#ox-plugin-compaction'
```

## Summarization Behavior

When `ox-core` invokes `compaction/compact`, `ox-plugin-compaction` runs these steps:

1. **Fair tool-output budgeting**: Allocates a `64,000`-character shared budget across `ToolResult` bodies in the summarizer transcript via fair water-filling allocation, keeping small outputs intact and truncating oversized outputs with `\n[truncated]`.
2. **File tracking (`<modified-files>` and `<read-files>`)**: Extracts modified files (`write`, `edit`, `multi_edit`, `patch`, `apply_patch`) and read files (`read`, `view`, `read_file`) from `path` or `file_path` tool-call arguments in the compacted prefix, merges them with any prior summary lists, and omits paths present in `<modified-files>` from `<read-files>`.
3. **Incremental merge**: When `previous_summary` is present (because an earlier `<compaction-summary>` leads the compacted prefix), switches from the initial compaction template to an incremental merge prompt so the summary updates across cycles while dropping obsolete details.
4. **Summary wrapping**: Wraps non-empty model output in `<compaction-summary>...</compaction-summary>` alongside any non-empty `<modified-files>`, `<read-files>`, `active_skills`, and `subagent_outputs` blocks forwarded by `ox-core`.

## Prompt Resolution

`ox-plugin-compaction` resolves its summarizer system prompt in precedence order (highest to lowest):

1. `<cwd>/.ox/prompts/compact.md`
2. `[compaction].prompt_file` (relative paths resolve against `<cwd>`)
3. `[compaction].prompt`
4. Default initial or incremental template

When `[compaction].compact_prompt_append` is non-empty, it is rendered with the same template placeholders and appended after the winning base prompt separated by a blank line.

Custom compaction prompts support [Template Placeholders] (`{{default}}`, `{{cwd}}`, and `{{model}}`).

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

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Protocol Behavior

- **`initialize`**: Reads `config.max_tokens` and returns a `PluginManifest` advertising `"compaction": true`.
- **`compaction/compact`**: Resolves the system prompt, formats the transcript with fair tool-output budgets plus any `hook_guidance` and `focus`, calls `host/complete`, extracts file lists, wraps the summary in `<compaction-summary>...</compaction-summary>`, and returns `{ summary }`.
- **`shutdown`**: Replies `{}` and exits cleanly.

[Compaction]: ../../docs/reference/core/compaction.md
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Methods]: ../../docs/reference/extensions/plugin-methods.md#compactioncompact
[Template Placeholders]: ../../docs/reference/core/system-prompt.md#template-placeholders
