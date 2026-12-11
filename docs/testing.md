---
title: Testing
description: Three-layer test pyramid covering unit, integration, and live provider contract tests.
---

`oxide-code` uses a 3-layer test pyramid across the workspace to keep default CI fast and deterministic while verifying real process boundaries and live provider contracts.

## Test Layers

- **Layer 1 (Unit)**: in-module `#[cfg(test)]` tests covering pure logic, parsers, SQLite stores, `Agent` and `PluginClient` protocol edge cases with scripted doubles, `ox-acp` stdio framing, and `ox-tui` / `ox-tui-svg` rendering.
- **Layer 2 (Offline integration)**: `tests/*.rs` suites running with zero external network access to exercise CLI binaries, real POSIX child processes, wire serialization against local `wiremock` servers, and repository guardrails (model names, skills, and TUI preview parity).
- **Layer 3 (Opt-in live smoke)**: `#[ignore]` integration tests in `crates/ox-core/tests/live.rs` verifying real LLM provider wire contracts.

Run Layers 1 and 2 together across all workspace crates:

```bash
cargo test --all-targets
```

## Snapshot Testing (`insta`)

Formatted text, tool output contracts, terminal frames, and SVG outputs use [`insta`][insta] snapshots:

- **Running and updating**: `cargo test` checks snapshots in place and fails on drift. Review and accept intentional updates interactively with `cargo insta review`, or overwrite in bulk with `INSTA_UPDATE=always cargo test`.
- **Snapshot boundaries**: Follow a one-test, one-snapshot rule. Use inline `@"..."` snapshots for concise or single-line outputs (including multi-width summaries), and one default-named `.snap` file per test for multi-line TUI frames, SVG documents, and `ox-plugin-tools` contract snapshots, joining width, case, or style matrices with `=== <label> ===` headers. Keep behavioral, state-machine, cursor, hit-map, and style / color assertions explicit.
- **Determinism and model names**: Pin terminal dimensions, use neutral synthetic paths, and avoid live wall-clock timestamps or host environment variables in snapshotted output. Use synthetic identifiers from `ox_core::test_support` (`TEST_MODEL`, `TEST_MODEL_ALT`, `TEST_PROVIDER`), or `"test-model"` in standalone plugins, because `crates/ox-core/tests/model_name_guard.rs` blocks hardcoded real provider model prefixes outside explicitly allowlisted model-aware files.

## Opt-in Live Smoke Tests

Run `crates/ox-core/tests/live.rs` with a local TOML configuration file (any valid `ox` config, never committed to the repository):

```bash
OX_LIVE_CONFIG=/path/to/config.toml cargo test -p ox-core --test live -- --ignored --nocapture
```

- `OX_LIVE_CONFIG` (required): path to the TOML configuration file defining providers and models.
- `OX_LIVE_MODEL` (optional): model alias to test, overriding `default_model` in the config file.

## Shared Test and Tooling Code

Organize shared test helpers into three layers:

1. **Workspace test support (`ox_core::test_support`)**: gated behind the `test-support` Cargo feature on `ox-core` for dev-dependencies across crates, providing synthetic model / provider identifiers, scripted wire and plugin doubles, and fluent test builders.
2. **Crate-local test helpers**: place shared unit-test fixtures under `#[cfg(test)] pub(crate) mod test_support` and helpers shared across `tests/*.rs` under `tests/common/mod.rs`.
3. **Internal cross-target crates**: extract an internal workspace crate (`publish = false`) when a generator binary and integration tests share implementation code.

For inline test fixtures and shell scripts:

- **Multi-line literals and inline scripts**: write multi-line test fixtures and inline shell scripts with `indoc!` or `formatdoc!` using raw strings (`r#"..."#`) to avoid double escaping and named captures for interpolated values. Never assemble them from `\n`-chained literals or `concat!(...)` fragments, and extract longer or reused scripts into `tests/fixtures/*.sh`.

## Benchmarks

Criterion microbenchmarks measure latency and throughput on core parsing and TUI rendering hot paths. Run `cargo bench -- --list` to inspect the current targets and benchmark groups.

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

[insta]: https://insta.rs/
