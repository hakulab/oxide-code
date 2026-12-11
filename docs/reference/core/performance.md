---
title: Performance
description: Measured binary footprint, startup latency, memory usage, and Criterion hot-path benchmarks for ox.
---

This page records measured binary size, startup latency, memory footprint, and Criterion microbenchmark numbers for `ox`, along with how to reproduce them locally.

## Methodology and Test Environment

All numbers on this page were collected with [`scripts/bench-footprint.nu`][bench-footprint] against a release build of `ox` (`lto = true`, `codegen-units = 1`, `strip = true` in `Cargo.toml`).

- **Date**: 2026-12-11
- **Commit**: `7fff30af`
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
| `ox`     | `ox 0.2.0-alpha.2`      | Native Rust (LTO, stripped) |   12.92 MiB |            5.62 ms |         6.11 ms |             7.19 MiB |    13.72 MiB |
| `claude` | `2.1.337 (Claude Code)` | Bundled Bun executable      |  393.29 MiB |           13.99 ms |        15.87 ms |            20.27 MiB |          n/a |
| `codex`  | `codex-cli 0.174.0`     | Native binary               |  406.84 MiB |           11.18 ms |        14.52 ms |            14.05 MiB |          n/a |
| `omp`    | `omp/19.4.7`            | Bundled Bun executable      |  239.77 MiB |           13.45 ms |        13.88 ms |            29.86 MiB |          n/a |

## Criterion Hot-Path Benchmarks

### `ox-core` Hot Paths

Benchmarks in [`crates/ox-core/benches/hot_paths.rs`][bench-hot-paths] cover SSE wire framing, context compaction, model catalog loading, and skill frontmatter parsing.

| Group                 | Benchmark                       | Workload                                                      |   Median |
| --------------------- | ------------------------------- | ------------------------------------------------------------- | -------: |
| `ox_core/compaction`  | `allocate_fair_budgets_64`      | Fair budget allocation across 64 items                        | 196.4 ns |
| `ox_core/compaction`  | `parse_compaction_summary`      | Parse compaction summary XML, file lists, and archive pointer | 909.2 ns |
| `ox_core/compaction`  | `truncate_chars_with_marker`    | UTF-8 character-safe truncation with marker                   |  1.41 µs |
| `ox_core/compaction`  | `find_cut_point_48_msgs`        | Locate compaction cut boundary in a 48-message session        |  2.02 µs |
| `ox_core/frontmatter` | `skill_parse`                   | Parse a `SKILL.md` frontmatter header and body                |  4.86 µs |
| `ox_core/catalog`     | `builtin`                       | Construct the built-in model catalog                          | 10.86 µs |
| `ox_core/sse`         | `openai_responses_64b_chunks`   | Parse an OpenAI Responses SSE stream in 64-byte chunks        | 22.80 µs |
| `ox_core/catalog`     | `from_toml_16_models`           | Parse a 16-model TOML catalog definition                      | 23.72 µs |
| `ox_core/sse`         | `anthropic_messages_64b_chunks` | Parse an Anthropic Messages SSE stream in 64-byte chunks      | 33.80 µs |

### `ox-tui` Rendering Hot Paths

Benchmarks in [`crates/ox-tui/benches/render.rs`][bench-render] cover incremental Markdown rendering, full terminal frame drawing at 120×40, and SVG snapshot generation.

| Group             | Benchmark                            | Workload                                                                |    Median |
| ----------------- | ------------------------------------ | ----------------------------------------------------------------------- | --------: |
| `ox_tui/markdown` | `render_markdown_incremental_warm`   | Warm incremental Markdown cache hit                                     |   2.24 µs |
| `ox_tui/ui`       | `render_populated_transcript_120x40` | Full Ratatui frame draw on a populated 4-turn transcript (120×40)       | 169.31 µs |
| `ox_tui/svg`      | `buffer_to_svg_120x40`               | Render a 120×40 Ratatui buffer to SVG                                   | 183.44 µs |
| `ox_tui/markdown` | `render_markdown_multi_block`        | Cold full Markdown parse with GFM table and `syntect` Rust highlighting | 442.28 µs |

At 169.31 µs per full 120×40 frame draw (~1.0% of the 16.67 ms 60 FPS frame budget) and 2.24 µs for warm incremental Markdown updates, frame rendering stays well under a 60 FPS budget.

[bench-footprint]: ../../../scripts/bench-footprint.nu
[bench-hot-paths]: ../../../crates/ox-core/benches/hot_paths.rs
[bench-render]: ../../../crates/ox-tui/benches/render.rs
