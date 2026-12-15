# ox-plugin-compaction

`ox-plugin-compaction` is the official conversation compaction plugin for `oxide-code`. It implements `compaction/compact` over the [Plugin Methods] protocol by formatting the compacted conversation prefix, delegating summarization to `host/complete`, and returning a wrapped `<compaction-summary>` payload. See [Compaction] for `ox-core`'s triggers, cut-point selection, and session persistence.

## Building

```bash
cargo build --release -p ox-plugin-compaction
nix build '.#ox-plugin-compaction'
```

## Summarization Behavior

When `ox-core` invokes `compaction/compact`, `ox-plugin-compaction` runs these steps:

1. **Prompt resolution and incremental merge**: Resolves the summarizer system prompt and switches from the initial compaction template to an incremental merge prompt when `previous_summary` is present so summaries update across cycles while dropping obsolete details.
2. **Transcript formatting and fair tool-payload budgeting**: Formats the compacted prefix, prepending `[PREVIOUS SUMMARY]` when `previous_summary` is not already embedded in `messages[0]` and stripping deterministically re-attached `<active-skills>`, `<subagent-outputs>`, and `<archived-transcript ... />` blocks from prior summaries. Serialized `ToolCall` arguments and `ToolResult` bodies share a fair water-filling character budget so small payloads stay intact while oversized ones truncate with `\n[truncated]`.
3. **Host completion**: Sends the resolved system prompt and formatted transcript back to `ox-core` via `host/complete`.
4. **File tracking and summary wrapping**: Strips any model-echoed `<compaction-summary>` wrapper or XML metadata blocks from the reply, extracts successful modified and read file paths from tool calls merged with prior summary lists (omitting modified paths from `<read-files>` and skipping failed tool calls), and wraps non-empty output in `<compaction-summary>...</compaction-summary>` alongside plugin-extracted `<modified-files>` and `<read-files>` blocks plus host-forwarded `active_skills` and `subagent_outputs` blocks.

See [`src/transcript.rs`](src/transcript.rs) for the character budget constant and tracked read / write tool names.

## Prompt Resolution

`ox-plugin-compaction` resolves its summarizer system prompt in precedence order (highest to lowest), falling through when a prompt file is empty or whitespace-only:

1. `<cwd>/.ox/prompts/compact.md` (loaded only when the host marks the workspace trusted)
2. `[compaction].prompt_file` (relative paths resolve against `<cwd>`)
3. `[compaction].prompt`
4. Default initial or incremental template

When `[compaction].compact_prompt_append` is non-empty, it is rendered with the same template placeholders and appended after the winning base prompt separated by a blank line.

Custom compaction prompts support [Template Placeholders].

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

- **`initialize`**: Reads `config.max_tokens` and returns a `PluginManifest` advertising `"compaction": true` and `protocol_version: 1`.
- **`compaction/compact`**: Rejects empty `messages` without a `previous_summary`, resolves the system prompt, formats the transcript with fair tool-payload budgets plus any `hook_guidance` and `focus`, calls `host/complete`, strips echoed wrappers, extracts file lists, wraps the summary in `<compaction-summary>...</compaction-summary>`, and returns `{ summary }`.
- **`shutdown`**: Replies `{}` and exits cleanly.

[Compaction]: ../../docs/reference/core/compaction.md
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Methods]: ../../docs/reference/extensions/plugin-methods.md#compactioncompact
[Template Placeholders]: ../../docs/reference/core/system-prompt.md#template-placeholders
