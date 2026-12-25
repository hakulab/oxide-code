# ox-plugin-compaction

`ox-plugin-compaction` is the official conversation compaction plugin for `oxide-code`. It implements `compaction/compact` over the [Plugin Methods] protocol by formatting the compacted conversation prefix, delegating summarization to `host/complete`, and returning plain summary prose with extracted file lists. See [Compaction] for host triggers, cut-point selection, `<compaction-summary>` envelope wrapping, and session persistence.

## Building

```bash
cargo build --release -p ox-plugin-compaction
nix build '.#ox-plugin-compaction'
```

## Summarization Behavior

When `ox` invokes `compaction/compact`, `ox-plugin-compaction` runs these steps:

1. **Prompt resolution and incremental merge**: Resolves the summarizer system prompt and switches from the initial compaction template to an incremental merge prompt when `previous_summary` is present so summaries update across cycles while dropping obsolete details.
2. **Transcript formatting and fair tool-payload budgeting**: Formats the compacted prefix, prepending `[PREVIOUS SUMMARY]` when `previous_summary` is present. Serialized tool call arguments and tool result bodies share a fair water-filling character budget so small payloads stay intact while oversized ones truncate with `\n[truncated]`.
3. **Host completion**: Sends the resolved system prompt and formatted transcript back to the host via `host/complete`.
4. **File tracking and summary sanitization**: Strips any model-echoed summary wrappers or XML metadata blocks from the reply, merges successful modified and read file paths with `previous_modified_files` and `previous_read_files` (omitting modified paths from `read_files` and skipping failed tool calls), and returns plain summary prose alongside structured `modified_files` and `read_files` arrays. The host renders the `<compaction-summary>` envelope one-way from the structured fields alongside active skills, subagent outputs, and the archived transcript pointer.

See [`src/transcript.rs`][transcript-rs] for the character budget constant and tracked read / write tool names.

## Prompt Resolution

`ox-plugin-compaction` resolves its summarizer system prompt in precedence order (highest to lowest), falling through when a prompt file is empty or whitespace-only:

1. `<cwd>/.ox/prompts/compact.md` (loaded only when the host marks the workspace trusted)
2. `[compaction].prompt_file` (absolute paths always resolve, while relative paths resolve against `<cwd>` only when the host marks the workspace trusted)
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

```toml title="config.toml"
[[plugins]]
name = "compaction"
config = { max_tokens = 2048 }
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Protocol Behavior

- **`initialize`**: Reads `config.max_tokens` and returns a plugin manifest advertising `"compaction": true`, `capabilities.cancellation = true`, and protocol version `1`.
- **`compaction/compact`**: Runs concurrently over bidirectional NDJSON-RPC 2.0, rejects empty `messages` without a `previous_summary`, resolves the system prompt, formats the transcript with fair tool-payload budgets plus optional focus and hook guidance, calls `host/complete` with cancellation forwarding, strips echoed wrappers, extracts file lists, and returns `{ summary, modified_files, read_files }` with plain Markdown prose and structured file arrays.
- **`$/cancelRequest`**: Cancels an in-flight `compaction/compact` request, forwards `$/cancelRequest` to its pending `host/complete` call, and replies with JSON-RPC error `-32800` while keeping the server healthy for subsequent requests.
- **`shutdown`**: Replies `{}` and exits cleanly.

[Compaction]: ../../docs/reference/core/compaction.md
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Methods]: ../../docs/reference/plugins/methods.md#compactioncompact
[Template Placeholders]: ../../docs/reference/core/system-prompt.md#template-placeholders
[transcript-rs]: src/transcript.rs
