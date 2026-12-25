# ox-plugin-tools

`ox-plugin-tools` is the official core filesystem, search, and shell tools plugin for `oxide-code`. It serves eager core tools and deferred background task controls (see [Provided Tools]) over the stdio NDJSON-RPC 2.0 [Plugin Protocol], with session-scoped file drift tracking, atomic writes, process-group isolation, background task notifications, and request cancellation.

## Building

```bash
cargo build --release -p ox-plugin-tools
nix build '.#ox-plugin-tools'
```

## Provided Tools

| Tool          | `display_arg` | `read_only` | `deferred` | Behavior                                                                                                                                                                                                                                                                                                                                              |
| ------------- | ------------- | ----------- | ---------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `read`        | `path`        | `true`      | `false`    | Reads files with 1-indexed line numbers, `offset` / `limit` slicing, 64 KiB output capping, UTF-8 BOM stripping, and binary checks                                                                                                                                                                                                                    |
| `write`       | `path`        | `false`     | `false`    | Creates parent directories, writes atomically via same-directory rename while preserving permissions, and checks drift on updates                                                                                                                                                                                                                     |
| `edit`        | `path`        | `false`     | `false`    | Applies an atomic `edits` batch (with per-edit `replace_all`) with BOM / CRLF preservation and unified diff display                                                                                                                                                                                                                                   |
| `glob`        | `pattern`     | `true`      | `false`    | Finds files matching a relative glob pattern (bare patterns match recursively), respecting `.gitignore` / `.ignore`, skipping VCS dirs, with `include_hidden` (default `true`) and `limit` caps                                                                                                                                                       |
| `grep`        | `pattern`     | `true`      | `false`    | Searches text files line-by-line by Rust regex or `literal` string with `glob`, `case_insensitive`, `context`, `files_only`, `include_hidden`, per-file caps, and binary skipping                                                                                                                                                                     |
| `bash`        | `command`     | `false`     | `false`    | Runs `sh -c` in an isolated Unix process group (`backgroundable: true`) with OS sandbox enforcement by default (`sandbox: false` requires a non-empty `reason`), 64 KiB output caps, spill log files, `run_in_background`, manual `task/detach` promotion, and default 120 s foreground auto-promotion (explicit `timeout_secs` hard-kills on expiry) |
| `bash_output` | `task_id`     | `true`      | `true`     | Reads buffered 64 KiB tail output, status, elapsed time, and `output_path` for a background bash task owned by the calling session with optional `tail_lines` and `wait_secs`                                                                                                                                                                         |
| `bash_stop`   | `task_id`     | `false`     | `true`     | Stops a running background bash task owned by the calling session and terminates its process group (`SIGTERM`, 500 ms grace period, then `SIGKILL`)                                                                                                                                                                                                   |

Shared behavior across these tools:

- **Read before modifying**: `write` and `edit` require an existing file to be read in the same session first, and each successful `write` or `edit` updates that session's recorded file state. If another session or process modifies or replaces the file, it must be read again before further edits. Calls without a `session_id` share a separate read history, and restarting or reloading the plugin process discards recorded read history.
- **Concurrent creation**: If another process creates a file while `write` is creating it, `write` leaves the existing file intact and fails with a precondition error requiring a read first.
- **Symlinks**: `write` and `edit` follow symlinks to existing files and reject dangling symlinks without replacing them.
- **Working directory resolution**: Relative paths and `bash` working directories resolve against the per-request `cwd` forwarded in `tool/call` (falling back to the process working directory when omitted). File paths treat `~` literally, so `~/notes` resolves to `<cwd>/~/notes`.
- **Parent directories**: `write` creates missing parent directories, but any directory traversed with `..` must already exist (for example, `missing/../notes` fails when `missing` does not exist).
- **OS sandbox enforcement**: When the host injects a resolved `sandbox` policy on `initialize`, `bash` executes inside the host OS sandbox by default (both foreground and background) unless called with `sandbox: false` and a non-empty `reason`. When `enforce_file_tools` is `true`, `read`, `glob`, and `grep` block or prune `deny_read_paths`, and `write` and `edit` require targets to canonicalize inside `writable_roots` outside `read_only_subpaths` and `deny_read_paths`.

## Configuration

`ox` auto-enables `ox-plugin-tools` under `name = "tools"` with `timeout_ms = 0` (unbounded per-RPC timeout so `bash` commands honor their own `timeout_secs` parameter) whenever the binary is available beside `ox` or on `PATH`. When `[sandbox]` is enabled in [Configuration], `ox` injects `sandbox` (the resolved `SandboxSpec`) and `ox_bin` into `initialize.params.config` while preserving any existing user-configured keys.

To enforce a host-side RPC timeout without repeating `command`:

```toml title="config.toml"
[[plugins]]
name = "tools"
timeout_ms = 60000
```

See [Official Plugins] to disable auto-enablement or override binary discovery.

## Protocol Behavior

- **`initialize`**: Returns a plugin manifest named `"ox-plugin-tools"` (protocol version `1`) advertising `cancellation`, `background_tasks`, and `task_detach` capabilities along with the eager and deferred tools listed in [Provided Tools].
- **`tool/call`**: Dispatches each call concurrently on its own task while serializing JSON-RPC response and notification frames through a dedicated writer task, so fast filesystem and search calls complete without blocking behind a long-running `bash` command.
- **`task/*` notifications**: Background `bash` tasks (`run_in_background: true`, manual `task/detach`, or 120 s auto-promotion) support up to 16 concurrent tasks with pre-created 10 MiB log files and 64 KiB per-stream tail buffers, emitting `task/started`, throttled `task/output` (100 ms / 4 KiB), and `task/finished` notifications.
- **`task/detach`**: Signals an in-flight foreground `bash` call identified by its JSON-RPC `request_id` to adopt the live process into the background task store (preserving buffered stdout, stderr, and spill output) and replies `{ "detached": true }` (or `{ "detached": false }` if unknown or already finished).
- **`task/cancel`**: Cancels a running background task by `task_id` (requiring a matching owning session when `session_id` is provided, and allowing session-agnostic host cancellations when `session_id` is omitted), terminates its process group, emits `task/finished` with `state: "cancelled"`, and replies `{ "cancelled": true }` (or `{ "cancelled": false }` if unknown, owned by another session, or already finished).
- **`$/cancelRequest`**: Cancels the matching in-flight request token, terminates any running `bash` process group (`SIGTERM`, 500 ms grace period, then `SIGKILL` escalation), and replies with JSON-RPC error `-32800` (`request cancelled`) while keeping the server healthy for subsequent calls.
- **`shutdown`**: Cancels and drains all remaining in-flight RPCs and live background bash tasks, replies `{}`, and exits cleanly (stdin EOF also cancels and drains in-flight and background tasks before exit).

[Configuration]: ../../docs/reference/core/configuration.md#sandbox
[Official Plugins]: ../../docs/reference/plugins/index.md
[Plugin Protocol]: ../../docs/reference/plugins/protocol.md
[Provided Tools]: #provided-tools
