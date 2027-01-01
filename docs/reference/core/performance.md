---
title: Performance
description: Measured binary footprint, startup latency, memory usage, and TUI frame budget for ox.
sidebar:
  order: 10
---

This page records measured binary size, startup latency, memory footprint, and TUI frame budget for `ox`, along with how to reproduce them locally (see [Testing][testing-benchmarks] for internal Criterion microbenchmarks and [Architecture Overview] for workspace crate boundaries).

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
- **TUI frame budget**: Median point estimates for full 120×40 frame draws and warm incremental Markdown updates from the `ox-tui` Criterion suite (100 samples per benchmark, see [Testing][testing-benchmarks] for full Criterion tables).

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

## TUI Frame Budget

On the test environment above, a full 120×40 terminal frame draw on a populated 4-turn transcript takes 136.47 µs (~0.8% of the 16.67 ms 60 FPS frame budget), and a warm incremental Markdown update takes 3.32 µs, keeping interactive rendering well within a 60 FPS budget.

For the full internal `ox-core` and `ox-tui` Criterion microbenchmark tables, see [Testing][testing-benchmarks].

[Architecture Overview]: ../../architecture/overview.md
[bench-footprint]: ../../../scripts/bench-footprint.nu
[testing-benchmarks]: ../../testing.md#benchmarks
