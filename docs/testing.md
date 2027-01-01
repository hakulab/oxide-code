---
title: Testing
description: Layered test pyramid covering unit, integration, and live provider contract tests.
---

`oxide-code` uses a layered test pyramid across the workspace to keep default CI fast and deterministic while verifying real process boundaries and live provider contracts.

## Test Layers

- **Layer 1 (Unit)**: in-module `#[cfg(test)]` tests covering pure logic, parsers, SQLite stores, `Agent` and `PluginClient` protocol edge cases with scripted doubles, `ox-acp` stdio framing, and `ox-tui` / `ox-tui-svg` rendering (see [Architecture Overview]).
- **Layer 2 (Offline integration)**: `tests/*.rs` suites running offline to exercise CLI binaries, real POSIX child processes, real-PTY interactive TUI smoke flows, wire serialization against local `wiremock` servers, and repository guardrails.
- **Layer 3 (Opt-in live smoke)**: `#[ignore]` integration tests verifying real LLM provider wire contracts and end-to-end [`ox run`][CLI] execution.

Run Layers 1 and 2 together across all workspace crates:

```bash
cargo test --all-targets
```

Target observable behavior, public contracts, and regression risks in unit and integration tests. Skip artificial coverage-padding tests that exercise unreachable private internals or derived `serde` boilerplate.

## Snapshot Testing (`insta`)

Formatted text, tool output contracts, terminal frames, and SVG outputs use [`insta`][insta] snapshots:

- **Running and updating**: `cargo test` checks snapshots in place and fails on drift. Review intentional updates interactively with `cargo insta review`, or overwrite in bulk with `INSTA_UPDATE=always cargo test`.
- **One snapshot per test**: Use inline `@"..."` snapshots for concise or single-line outputs, and one default-named `.snap` file per test for multi-line TUI frames, SVG documents, and `ox-plugin-tools` contracts. Join width, case, or style matrices with `=== <label> ===` headers.
- **Width matrices and suite layout**: Sample representative width breakpoints (such as narrow, medium, and wide) for width matrices, and split large snapshot or unit test suites by topic.
- **Explicit assertions**: Keep behavioral, state-machine, cursor, hit-map, and style / color assertions explicit in test code.
- **Determinism**: Pin terminal dimensions, use neutral synthetic paths, and avoid wall-clock timestamps or host environment variables in snapshotted output.
- **Synthetic model names**: Use `TEST_MODEL`, `TEST_MODEL_ALT`, and `TEST_PROVIDER` from `ox_core::test_support` (or `"test-model"` in standalone plugins). An integration guardrail test blocks hardcoded real provider model prefixes outside allowlisted model-aware files.

## Wire Schema Compatibility

`cargo test -p ox-protocol` runs `wire_schema_matches_golden` to detect any wire schema drift against `schemas/v1/wire-schema.json` and `v1_wire_types_tolerate_unknown_fields` to enforce unknown-field tolerance (see [Plugin Protocol]). After an intentional wire DTO change, regenerate the golden schema with:

```bash
UPDATE_WIRE_SCHEMA=1 cargo test -p ox-protocol
```

## Opt-in Live Smoke Tests

Run the `live` target in `ox-core` for provider wire contracts, usage, and prompt caching, or `live_cli` in `ox` for end-to-end `ox run` text and tool-call roundtrips, using any valid local `ox` [TOML configuration][Configuration] file (never committed to the repository):

```bash
OX_LIVE_CONFIG=/path/to/config.toml cargo test -p ox-core --test live -- --ignored --nocapture
OX_LIVE_CONFIG=/path/to/config.toml cargo test -p ox --test live_cli -- --ignored --nocapture
```

- `OX_LIVE_CONFIG` (required): path to the TOML configuration file defining providers and models.
- `OX_LIVE_MODEL` (optional): model alias to test, overriding `default_model` in the config file.

## Live Interactive TUI Verification (`tmux`)

When changing interactive TUI layout, overlays, composer modes, or keybindings, run a live `tmux` smoke pass alongside static and animated `.webp` previews to verify real terminal input, escape-sequence handling, and redraw behavior.

Build `ox`, launch it in a detached `tmux` pane at a fixed geometry (such as `104x30`) with `--no-session` and a temporary config, drive keystrokes with `tmux send-keys`, and inspect rendered frames with `tmux capture-pane -p`:

```bash
cargo build -p ox
tmux new-session -d -s ox-tui-check -x 104 -y 30 \
  "target/debug/ox --config /path/to/config.toml --no-session --trust"
sleep 0.5
tmux capture-pane -t ox-tui-check -p
tmux send-keys -t ox-tui-check "/help" Enter
sleep 0.3
tmux capture-pane -t ox-tui-check -p
tmux send-keys -t ox-tui-check Escape
sleep 0.3
tmux send-keys -t ox-tui-check "!"
sleep 0.3
tmux capture-pane -t ox-tui-check -p
tmux send-keys -t ox-tui-check Escape
sleep 0.3
tmux send-keys -t ox-tui-check C-c
sleep 0.3
tmux send-keys -t ox-tui-check C-c
tmux kill-session -t ox-tui-check 2>/dev/null || true
```

Exercise the startup welcome screen, interactive overlays (such as `/help` and pickers), shell composer mode (`!`), affected keybindings, and clean exit before finishing.

## Shared Test and Tooling Code

Organize shared test helpers into these layers:

1. **Workspace test support (`ox_core::test_support`)**: gated behind the `test-support` Cargo feature on `ox-core` for dev-dependencies across crates, providing synthetic model / provider identifiers, scripted wire and plugin doubles, and fluent test builders.
2. **Crate-local test helpers**: place shared unit-test fixtures under `#[cfg(test)] pub(crate) mod test_support` and helpers shared across `tests/*.rs` under `tests/common/mod.rs`.
3. **Internal cross-target crates**: extract an internal workspace crate (`publish = false`) when a generator binary and integration tests share implementation code.

Keep multi-line, control-flow, reused, or protocol shell fixtures in `tests/fixtures/*.sh`, while trivial one- or two-line literal commands may stay inline. Pass paths and other dynamic inputs as arguments and use named flags for optional behavior. For multiline text fixtures in Rust, use `indoc!` or `formatdoc!` with named captures for interpolation and raw strings (`r"..."`, `r#"..."#`) to avoid escaping. Never build them from `\n`-chained literals or `concat!(...)` fragments.

## Benchmarks

Criterion microbenchmarks measure latency and throughput on core parsing and TUI rendering hot paths (see [Performance] for binary footprint, startup latency, memory usage, and the recorded test environment). Run `cargo bench -- --list` to inspect the current targets and benchmark groups.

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

In CI, `.github/workflows/benchmarks.yml` compile-checks both targets on pull requests that touch workspace manifests, `crates/*/benches/**`, or the workflow itself, and runs the full suite weekly (Monday 03:00 UTC) or via `workflow_dispatch`.

### Recorded Criterion Baselines

Median point estimates (100 samples per benchmark) collected with `scripts/bench-footprint.nu --build --criterion` on the test environment recorded in [Performance].

#### `ox-core` Hot Paths

Benchmarks in [`crates/ox-core/benches/hot_paths.rs`][bench-hot-paths] (under `ox_core/*` Criterion groups) cover SSE wire framing, context compaction, model catalog loading, and skill frontmatter parsing.

| Group         | Benchmark                       | Workload                                                       |   Median |
| ------------- | ------------------------------- | -------------------------------------------------------------- | -------: |
| `compaction`  | `allocate_fair_budgets_64`      | Fair budget allocation across 64 items                         | 210.7 ns |
| `compaction`  | `render_compaction_summary`     | Render compaction summary XML, file lists, and archive pointer |  1.29 µs |
| `compaction`  | `truncate_chars_with_marker`    | UTF-8 character-safe truncation with marker                    |  1.60 µs |
| `frontmatter` | `skill_parse`                   | Parse a `SKILL.md` frontmatter header and body                 |  5.26 µs |
| `compaction`  | `find_cut_point_48_msgs`        | Locate compaction cut boundary in a 48-message session         |  7.47 µs |
| `catalog`     | `builtin`                       | Construct the built-in model catalog                           | 23.17 µs |
| `catalog`     | `from_toml_16_models`           | Parse a 16-model TOML catalog definition                       | 27.82 µs |
| `sse`         | `openai_responses_64b_chunks`   | Parse an OpenAI Responses SSE stream in 64-byte chunks         | 29.88 µs |
| `sse`         | `anthropic_messages_64b_chunks` | Parse an Anthropic Messages SSE stream in 64-byte chunks       | 43.29 µs |

#### `ox-tui` Rendering Hot Paths

Benchmarks in [`crates/ox-tui/benches/render.rs`][bench-render] (under `ox_tui/*` Criterion groups) cover incremental Markdown rendering, full terminal frame drawing at 120×40, and SVG snapshot generation.

| Group      | Benchmark                            | Workload                                                                |    Median |
| ---------- | ------------------------------------ | ----------------------------------------------------------------------- | --------: |
| `markdown` | `render_markdown_incremental_warm`   | Warm incremental Markdown cache hit                                     |   3.32 µs |
| `ui`       | `render_populated_transcript_120x40` | Full Ratatui frame draw on a populated 4-turn transcript (120×40)       | 136.47 µs |
| `svg`      | `buffer_to_svg_120x40`               | Render a 120×40 Ratatui buffer to SVG                                   | 190.22 µs |
| `markdown` | `render_markdown_multi_block`        | Cold full Markdown parse with GFM table and `syntect` Rust highlighting | 482.26 µs |

[Architecture Overview]: architecture/overview.md
[bench-hot-paths]: ../crates/ox-core/benches/hot_paths.rs
[bench-render]: ../crates/ox-tui/benches/render.rs
[CLI]: reference/core/cli.md#ox-run
[Configuration]: reference/core/configuration.md
[insta]: https://insta.rs/
[Performance]: reference/core/performance.md
[Plugin Protocol]: reference/plugins/protocol.md#wire-compatibility-and-schema-diff-gate
