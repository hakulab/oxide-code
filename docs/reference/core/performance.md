---
title: Performance
description: Measured binary footprint, startup latency, memory usage, and Criterion hot-path benchmarks for ox.
sidebar:
  order: 10
---

This page records measured binary size, startup latency, memory footprint, and Criterion microbenchmark numbers for `ox`, along with how to reproduce them locally (see [Testing][testing-benchmarks] for Criterion benchmark commands and [Architecture Overview] for workspace crate boundaries).

## Methodology and Test Environment

All numbers on this page were collected with [`scripts/bench-footprint.nu`][bench-footprint] against a release build of `ox` (`lto = "thin"`, `codegen-units = 1`, `strip = true` in `Cargo.toml`).

- **Date**: 2026-12-31
- **Commit**: `c500f92e2`
- **Hardware**: Apple M1 Pro (8 cores, `arm64`)
- **OS**: macOS 27.2.1 (`26B131`)
- **Toolchain**: `rustc 1.100.1 (20ddd0171 2026-11-25)`

How each metric is measured:

- **Binary size**: Size of the resolved executable on disk in MiB, following symlinks and shell wrapper scripts to the underlying binary.
- **`--version` startup**: Median and p95 wall-clock time across 20 sequential invocations of `<cli> --version`.
- **`--version` peak RSS**: Median peak resident set size across 5 invocations using `/usr/bin/time -l` on macOS (bytes converted to MiB) or `/usr/bin/time -v` on Linux (KiB converted to MiB).
- **Idle PTY RSS**: Resident set size of `ox --config <minimal-config> --no-session --trust` run from an empty temporary working directory and sampled via `ps -o rss=` after 2 seconds in a PTY via `script` once the initial TUI frame renders.
- **Criterion hot paths**: Median point estimates from `cargo bench -p ox-core --bench hot_paths` and `cargo bench -p ox-tui --bench render` (100 samples per benchmark).

### Reproducing Locally

Run the benchmark script from the repository root inside the Nix development shell:

```bash
nix develop -c ./scripts/bench-footprint.nu --build --compare --criterion
```

The script prints structured JSON to stdout. Omit `--compare` and `--criterion` for a quick footprint check of `ox` alone. Missing comparison CLIs on `PATH` are skipped automatically.

## CLI Footprint and Startup

The tables below compare `ox` against other coding agent CLIs installed on the same host, spanning native binaries (`ox`, `codex`) and Bun-bundled JavaScript executables (`claude`, `omp`). Because `--version` exits before initializing interactive UIs, plugin hosts, or network clients, it measures baseline binary launch overhead.

### Binary Footprint

| CLI      | Version                 | Runtime / Packaging              | Binary Size |
| -------- | ----------------------- | -------------------------------- | ----------: |
| `ox`     | `ox 0.4.0`              | Native Rust (Thin LTO, stripped) |   22.99 MiB |
| `claude` | `2.1.358 (Claude Code)` | Bundled Bun executable           |  324.00 MiB |
| `codex`  | `codex-cli 0.180.0`     | Native binary                    |  442.20 MiB |
| `omp`    | `omp/19.8.15`           | Bundled Bun executable           |  301.03 MiB |

### Startup Latency and Memory

| CLI      | `--version` Median | `--version` p95 | `--version` Peak RSS | Idle PTY RSS |
| -------- | -----------------: | --------------: | -------------------: | -----------: |
| `ox`     |            6.62 ms |         7.41 ms |             7.70 MiB |    15.78 MiB |
| `claude` |           15.30 ms |        18.04 ms |            24.67 MiB |          n/a |
| `codex`  |           13.29 ms |        15.47 ms |            14.16 MiB |          n/a |
| `omp`    |           25.74 ms |        30.71 ms |            23.45 MiB |          n/a |

## Criterion Hot-Path Benchmarks

### `ox-core` Hot Paths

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

### `ox-tui` Rendering Hot Paths

Benchmarks in [`crates/ox-tui/benches/render.rs`][bench-render] (under `ox_tui/*` Criterion groups) cover incremental Markdown rendering, full terminal frame drawing at 120×40, and SVG snapshot generation.

| Group      | Benchmark                            | Workload                                                                |    Median |
| ---------- | ------------------------------------ | ----------------------------------------------------------------------- | --------: |
| `markdown` | `render_markdown_incremental_warm`   | Warm incremental Markdown cache hit                                     |   3.32 µs |
| `ui`       | `render_populated_transcript_120x40` | Full Ratatui frame draw on a populated 4-turn transcript (120×40)       | 136.47 µs |
| `svg`      | `buffer_to_svg_120x40`               | Render a 120×40 Ratatui buffer to SVG                                   | 190.22 µs |
| `markdown` | `render_markdown_multi_block`        | Cold full Markdown parse with GFM table and `syntect` Rust highlighting | 482.26 µs |

At 136.47 µs per full 120×40 frame draw (~0.8% of the 16.67 ms 60 FPS frame budget) and 3.32 µs for warm incremental Markdown updates, frame rendering stays well under a 60 FPS budget.

[Architecture Overview]: ../../architecture/overview.md
[bench-footprint]: ../../../scripts/bench-footprint.nu
[bench-hot-paths]: ../../../crates/ox-core/benches/hot_paths.rs
[bench-render]: ../../../crates/ox-tui/benches/render.rs
[testing-benchmarks]: ../../testing.md#benchmarks
