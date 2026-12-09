---
title: Testing
description: Three-layer test pyramid covering unit, integration, and live provider contract tests.
---

`oxide-code` uses a 3-layer test pyramid across the workspace to keep default CI fast and deterministic while still verifying real process boundaries and live provider contracts.

## Layer 1: Unit Tests

In-module `#[cfg(test)]` tests cover:

- Pure logic and parsers.
- SQLite `StateStore` and `SessionStore` CRUD.
- The `Agent` loop with `ScriptedWire`.
- `PluginClient` protocol edge cases with `ScriptedPlugin`.
- `ox-acp` `serve_stdio` over `tokio::io::duplex`.
- `ox-tui` `App` state and `run_loop` with `TestBackend`.
- `ox-tui-svg` rendering.

### Snapshot Testing (`insta`)

Formatted text, terminal frame, and SVG outputs use [`insta`](https://insta.rs/) snapshots:

- **Running and updating**: `cargo test` checks snapshots in place and fails on drift. Review and accept intentional updates interactively with `cargo insta review`, or overwrite in bulk with `INSTA_UPDATE=always cargo test`.
- **Snapshot boundaries**: Follow a one-test, one-snapshot rule. Use inline `@"..."` snapshots for concise or single-line outputs (including multi-width summaries), and one default-named `.snap` file per test for multi-line TUI frames and SVG documents, joining width or style matrices with `=== <label> ===` headers. Keep behavioral, state-machine, cursor, hit-map, and style / color assertions explicit.
- **Determinism**: Pin terminal dimensions, use neutral synthetic paths, and avoid live wall-clock timestamps or host environment variables in snapshotted output.

## Layer 2: Offline Integration Tests

Integration tests under `tests/*.rs` run with zero external network access and exercise cross-crate, OS-process, and wire-serialization boundaries:

- `crates/ox/tests/cli_run.rs`: invokes `ox run` and `ox sessions` against a local `wiremock` server, covering tool round-trips, `-a` / `--attach` multimodal payloads, session lifecycle (`--continue`, `--fork`, `list`, `delete`), and `--trust` command hooks.
- `crates/ox/tests/cli_acp.rs`: drives `ox acp` over real child process stdin / stdout NDJSON against `wiremock`, covering `initialize`, `session/new`, `session/prompt`, `session/cancel`, and `shutdown`.
- `crates/ox-core/tests/plugin_subprocess.rs`: exercises `PluginClient::spawn` against real POSIX shell subprocesses, covering `env` forwarding, `tool/call`, `shutdown`, unexpected exit, and timeout cleanup.
- `crates/ox-tui-previews/tests/tui_previews.rs`: verifies deterministic intermediate-SVG SHA-256 parity and asset presence for `ox-tui` static WebP previews and the animated hero demo.
- `plugins/ox-plugin-mcp/tests/mcp_bridge.rs`: launches `ox-plugin-mcp` via `PluginClient::spawn` against a local Streamable HTTP MCP `wiremock` server.

Run Layers 1 and 2 together across all workspace crates:

```bash
cargo test --all-targets
```

## Layer 3: Opt-in Live Smoke Tests

Opt-in integration tests in `crates/ox-core/tests/live.rs` verify real LLM provider wire contracts. They are marked `#[ignore]` so default `cargo test` runs stay offline and deterministic:

- `live_text_completion`: basic streaming text completion.
- `live_tool_call_roundtrip`: multi-turn tool call and tool result replay.
- `live_multimodal_image_attachment`: inline 1x1 PNG `ContentBlock::Attachment` encoding.
- `live_streaming_cancellation`: dropping an in-flight `EventStream` after the first delta without panic or transport hang.

Run them with a local TOML configuration file (any valid `ox` config, never committed to the repository):

```bash
OX_LIVE_CONFIG=/path/to/config.toml cargo test -p ox-core --test live -- --ignored --nocapture
```

- `OX_LIVE_CONFIG` (required): path to the TOML configuration file defining providers and models.
- `OX_LIVE_MODEL` (optional): model alias to test, overriding `default_model` in the config file.

## Shared Test and Tooling Code

- **Unit-test helpers within a crate**: place shared unit-test fixtures under `#[cfg(test)] pub(crate) mod test_support` (for example `crates/ox-tui/src/test_support.rs`).
- **Integration-test helpers within a crate**: place helpers shared across `tests/*.rs` under `tests/common/mod.rs` (for example `crates/ox/tests/common/mod.rs`).
- **Code shared across Cargo target kinds**: when a generator binary and integration tests share implementation code, extract an internal workspace crate (`publish = false`) such as `crates/ox-tui-previews`, avoiding `#[path = ...]` imports across `examples/` and `tests/`.

## Benchmarks

Criterion microbenchmarks measure latency and throughput on core parsing and TUI rendering hot paths across two workspace targets:

| Crate     | Target      | Group                 | Covered hot paths                                                                               |
| --------- | ----------- | --------------------- | ----------------------------------------------------------------------------------------------- |
| `ox-core` | `hot_paths` | `ox_core/compaction`  | Fair budget allocation, UTF-8 truncation, compaction cut points, and compaction summary parsing |
| `ox-core` | `hot_paths` | `ox_core/catalog`     | Built-in `ModelCatalog` load and custom TOML catalog parsing                                    |
| `ox-core` | `hot_paths` | `ox_core/sse`         | Chunked OpenAI Responses and Anthropic Messages SSE stream parsing                              |
| `ox-core` | `hot_paths` | `ox_core/frontmatter` | Skill Markdown frontmatter parsing                                                              |
| `ox-tui`  | `render`    | `ox_tui/markdown`     | Multi-block `render_markdown` and warm-cache `render_markdown_incremental`                      |
| `ox-tui`  | `render`    | `ox_tui/ui`           | Populated transcript frame draw (`render`) on a 120x40 `TestBackend`                            |
| `ox-tui`  | `render`    | `ox_tui/svg`          | 120x40 terminal buffer conversion via `render_buffer_to_svg`                                    |

Common local commands:

```bash
# Compile-check all benchmark targets without running them
cargo bench --no-run

# Smoke-test every benchmark once without statistical sampling
cargo bench --bench hot_paths --bench render -- --test

# Run the full Criterion benchmark suite
cargo bench --bench hot_paths --bench render

# Compare before / after a change with named baselines
cargo bench --bench hot_paths --bench render -- --save-baseline before
cargo bench --bench hot_paths --bench render -- --baseline before
```

In CI, `.github/workflows/benchmarks.yml` compile-checks both targets on pull requests that touch `Cargo.toml`, `Cargo.lock`, `crates/*/Cargo.toml`, `crates/*/benches/**`, or the workflow file itself, and runs the full suite on a weekly Monday 03:00 UTC schedule or via `workflow_dispatch`.
