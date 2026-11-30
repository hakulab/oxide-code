# External Extension Protocols

oxide-code avoids in-process plugin runtimes (WASM, dynamic libraries, or embedded scripting). All extensibility uses three OS-isolated mechanisms.

## 1. Command Hooks (Short-Lived)

Hooks are short-lived child processes invoked at lifecycle events (such as before / after tool calls, prompt submission, or session boundaries).

- **Input**: Event payload serialized as JSON on `stdin`.

- **Output**: Optional structured JSON on `stdout` containing a `hookSpecificOutput` object (for example, to inject context, rewrite arguments, or return a decision).

- **Control flow**:

  - Exit code `0`: Success. `hookSpecificOutput` (if present) is applied.
  - Exit code `2`: Blocking decision. The action is denied and `stderr` (or the structured reason) is surfaced to the model or user.
  - Any other non-zero exit code: Non-blocking hook failure, logged and surfaced as a warning.

## 2. Plugins (Long-Lived Stdio JSON-RPC)

Plugins are long-lived child processes spawned by `ox-core` that communicate over line-delimited JSON-RPC 2.0 on `stdin` / `stdout` (with `stderr` reserved for diagnostics).

- Plugins declare capabilities during initialization (such as external tools, slash commands, or resource providers).
- Tool invocations and lifecycle notifications are dispatched asynchronously as JSON-RPC requests and notifications.
- Process isolation ensures a misbehaving plugin cannot crash the core harness or access its memory.
- `plugins/ox-plugin-mcp` uses this protocol to expose MCP servers as standard `ox` tools.

## 3. Declarative Packages

Declarative packages are directory-based bundles of static assets (skills, agent roles, prompt templates, and hook or plugin manifests) discovered from user and project configuration paths without requiring compiled code.
