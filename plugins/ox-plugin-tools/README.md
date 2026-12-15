# ox-plugin-tools

`ox-plugin-tools` is the official core filesystem, search, and shell tools plugin for `oxide-code`. It serves `read`, `write`, `edit`, `glob`, `grep`, and `bash` over the stdio NDJSON-RPC 2.0 [Plugin Protocol] with a session-scoped file drift tracker, atomic writes, process-group isolation, and `$/cancelRequest` cancellation.

## Building

```bash
cargo build --release -p ox-plugin-tools
nix build '.#ox-plugin-tools'
```

## Provided Tools

| Tool    | `display_arg` | `read_only` | Behavior                                                                                                                                                                                        |
| ------- | ------------- | ----------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `read`  | `path`        | `true`      | Reads files with 1-indexed line numbers, `offset` / `limit` slicing, 64 KiB output capping, UTF-8 BOM stripping, and binary checks                                                              |
| `write` | `path`        | `false`     | Creates parent directories, writes atomically via same-directory rename while preserving permissions, and checks drift on updates                                                               |
| `edit`  | `path`        | `false`     | Applies an atomic `edits` batch (with per-edit `replace_all`) with BOM / CRLF preservation and unified diff display                                                                             |
| `glob`  | `pattern`     | `true`      | Finds files matching a relative glob pattern (bare patterns match recursively), respecting `.gitignore` / `.ignore`, skipping VCS dirs, with `include_hidden` (default `true`) and `limit` caps |
| `grep`  | `pattern`     | `true`      | Searches text files line-by-line by Rust regex or `literal` string with `glob`, `case_insensitive`, `context`, `files_only`, `include_hidden`, per-file caps, and binary skipping               |
| `bash`  | `command`     | `false`     | Runs `sh -c` in an isolated Unix process group with `timeout_secs` (default `120`), 64 KiB output caps, and spill log files                                                                     |

Shared behavior across these tools:

- **File drift tracking**: All tools share a single `FileTracker` (`dev`, `ino`, `mtime`, `len`) across the plugin process lifetime.
- **Read-before-modify precondition**: Existing files must be read before `write` or `edit` modifies them, and external edits or atomic renames trigger a precondition error until the file is read again.
- **Working directory resolution**: Relative paths and `bash` working directories resolve against the per-request `cwd` forwarded in `tool/call` (falling back to the process working directory when omitted).

## Configuration

`ox` auto-enables `ox-plugin-tools` under `name = "tools"` with `timeout_ms = 0` (unbounded per-RPC timeout so `bash` commands honor their own `timeout_secs` parameter) whenever the binary is available beside `ox` or on `PATH`. It accepts no `[[plugins]].config` options.

To enforce a host-side RPC timeout without repeating `command`:

```toml
[[plugins]]
name = "tools"
timeout_ms = 60000
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Protocol Behavior

- **`initialize`**: Returns a `PluginManifest` named `"ox-plugin-tools"` advertising `read`, `write`, `edit`, `glob`, `grep`, and `bash` with `deferred: false`.
- **`tool/call`**: Dispatches each call concurrently on its own task while serializing JSON-RPC response frames through a dedicated writer task, so fast filesystem and search calls complete without blocking behind a long-running `bash` command.
- **`$/cancelRequest`**: Cancels the matching in-flight request token, terminates any running `bash` process group (`SIGTERM`, 200 ms grace period, then `SIGKILL` escalation), and replies with JSON-RPC error `-32800` (`request cancelled`) while keeping the server healthy for subsequent calls.
- **`shutdown`**: Cancels and drains all remaining in-flight tasks, replies `{}`, and exits cleanly (stdin EOF also cancels and drains in-flight tasks before exit).

[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/extensions/plugin-protocol.md
