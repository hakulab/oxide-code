---
title: Performance
description: Measured binary footprint, startup latency, memory usage, and Criterion hot-path benchmarks for ox.
---

This page records measured binary size, startup latency, memory footprint, and Criterion microbenchmark numbers for `ox`, along with how to reproduce them locally.

## Methodology and Test Environment

All numbers on this page were collected with [`scripts/bench-footprint.nu`](https://github.com/hakulab/oxide-code/blob/main/scripts/bench-footprint.nu) against a release build of `ox` (`lto = true`, `codegen-units = 1`, `strip = true` in `Cargo.toml`).

- **Date**: 2026-12-09
- **Commit**: `32105532`
- **Hardware**: Apple M1 Pro (8 cores, `arm64`)
- **OS**: macOS 27.2.1 (`26B131`)
- **Toolchain**: `rustc 1.100.1 (20ddd0171 2026-11-25)`

How each metric is measured:

- **Binary size**: Size of the resolved executable on disk in MiB, following symlinks and shell wrapper scripts to the underlying binary.
- **`--version` startup**: Median and p95 wall-clock time across 20 sequential invocations of `<cli> --version`.
- **`--version` peak RSS**: Median peak resident set size across 5 invocations using `/usr/bin/time -l` on macOS (bytes converted to MiB) or `/usr/bin/time -v` on Linux (KiB converted to MiB).
- **Idle PTY RSS**: Resident set size of `ox --no-session --model claude-sonnet-5-5 --trust` sampled via `ps -o rss=` after 2 seconds in a PTY via `script` once the initial TUI frame renders.
- **Criterion hot paths**: Median point estimates from `cargo bench -p ox-core --bench hot_paths` and `cargo bench -p ox-tui --bench render` (100 samples per benchmark).

### Reproducing Locally

Run the benchmark script from the repository root inside the Nix development shell:

```bash
nix develop -c ./scripts/bench-footprint.nu --build --compare --criterion
```

The script prints structured JSON to stdout. Omit `--compare` and `--criterion` for a quick footprint check of `ox` alone. Missing comparison CLIs on `PATH` are skipped automatically.

## CLI Footprint and Startup

The table below compares `ox` against other coding agent CLIs installed on the same host. These tools ship different architectures and runtimes: `ox` is a stripped native Rust binary with out-of-process extensions, `codex` is a larger native binary, and `claude` and `omp` are standalone Bun-compiled executables that bundle a JavaScript runtime. Because `--version` exits before initializing full interactive UIs, plugin hosts, or network clients, it measures baseline binary launch overhead.

| CLI      | Version                 | Runtime / Packaging         | Binary Size | `--version` Median | `--version` p95 | `--version` Peak RSS | Idle PTY RSS |
| -------- | ----------------------- | --------------------------- | ----------: | -----------------: | --------------: | -------------------: | -----------: |
| `ox`     | `ox 0.2.0-alpha.1`      | Native Rust (LTO, stripped) |   12.46 MiB |            6.95 ms |        15.39 ms |             7.11 MiB |    12.30 MiB |
| `claude` | `2.1.337 (Claude Code)` | Bundled Bun executable      |  393.29 MiB |           15.62 ms |        17.22 ms |            20.27 MiB |          n/a |
| `codex`  | `codex-cli 0.174.0`     | Native binary               |  406.84 MiB |           12.47 ms |        15.02 ms |            14.03 MiB |          n/a |
| `omp`    | `omp/19.4.7`            | Bundled Bun executable      |  239.77 MiB |           13.82 ms |        15.79 ms |            29.84 MiB |          n/a |

## Criterion Hot-Path Benchmarks

### `ox-core` Hot Paths

Benchmarks in [`crates/ox-core/benches/hot_paths.rs`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-core/benches/hot_paths.rs) cover SSE wire framing, context compaction, model catalog loading, and skill frontmatter parsing.

| Group                 | Benchmark                       | Workload                                                      |   Median |
| --------------------- | ------------------------------- | ------------------------------------------------------------- | -------: |
| `ox_core/compaction`  | `allocate_fair_budgets_64`      | Fair budget allocation across 64 items                        | 195.0 ns |
| `ox_core/frontmatter` | `skill_parse`                   | Parse a `SKILL.md` frontmatter header and body                | 616.1 ns |
| `ox_core/compaction`  | `parse_compaction_summary`      | Parse compaction summary XML, file lists, and archive pointer | 914.1 ns |
| `ox_core/compaction`  | `truncate_chars_with_marker`    | UTF-8 character-safe truncation with marker                   |  1.41 µs |
| `ox_core/compaction`  | `find_cut_point_48_msgs`        | Locate compaction cut boundary in a 48-message session        |  2.02 µs |
| `ox_core/catalog`     | `builtin`                       | Construct the built-in model catalog                          | 10.79 µs |
| `ox_core/catalog`     | `from_toml_16_models`           | Parse a 16-model TOML catalog definition                      | 23.20 µs |
| `ox_core/sse`         | `openai_responses_64b_chunks`   | Parse an OpenAI Responses SSE stream in 64-byte chunks        | 44.00 µs |
| `ox_core/sse`         | `anthropic_messages_64b_chunks` | Parse an Anthropic Messages SSE stream in 64-byte chunks      | 62.88 µs |

### `ox-tui` Rendering Hot Paths

Benchmarks in [`crates/ox-tui/benches/render.rs`](https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/benches/render.rs) cover incremental Markdown rendering, full terminal frame drawing at 120x40, and SVG snapshot generation.

| Group             | Benchmark                            | Workload                                                                |    Median |
| ----------------- | ------------------------------------ | ----------------------------------------------------------------------- | --------: |
| `ox_tui/markdown` | `render_markdown_incremental_warm`   | Warm incremental Markdown cache hit                                     |   2.26 µs |
| `ox_tui/ui`       | `render_populated_transcript_120x40` | Full Ratatui frame draw on a populated 4-turn transcript (120x40)       | 150.44 µs |
| `ox_tui/svg`      | `buffer_to_svg_120x40`               | Render a 120x40 Ratatui buffer to SVG                                   | 183.73 µs |
| `ox_tui/markdown` | `render_markdown_multi_block`        | Cold full Markdown parse with GFM table and `syntect` Rust highlighting | 441.94 µs |

At 150.44 µs per full 120x40 frame draw and 2.26 µs for warm incremental Markdown updates, frame rendering stays well under a 16.67 ms (60 FPS) budget.
