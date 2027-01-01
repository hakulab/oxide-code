---
name: benchmarks
description: >-
  Run footprint, startup, RSS, and Criterion benchmarks for ox and refresh published benchmark
  surfaces (docs/reference/core/performance.md, docs/testing.md, docs/assets/social-preview.svg,
  and rounded headline claims when thresholds shift). Use after performance optimizations affecting
  binary size, startup latency, memory footprint, or hot-path rendering / parsing, or whenever
  updating published benchmarks or social-preview metrics.
on-files:
  - docs/reference/core/performance.md
  - docs/testing.md
  - docs/assets/social-preview.svg
  - scripts/bench-footprint.nu
  - crates/*/benches/*.rs
---

# Benchmarks

Measure `ox` binary size, startup latency, memory footprint, and Criterion hot paths with `scripts/bench-footprint.nu`, keeping [`docs/reference/core/performance.md`][performance] as the home for user-facing footprint, startup, memory, TUI frame budget, environment metadata, and methodology, and [`docs/testing.md`][testing-benchmarks] as the home for internal Criterion microbenchmark tables and CI baselines.

## When to Run

- After performance optimizations or dependency / profile changes affecting binary size, startup latency, idle RSS, or Criterion hot paths.
- Before a release or when refreshing comparison CLI versions.
- When editing `docs/reference/core/performance.md` or `docs/assets/social-preview.svg`.

## Workflow

1. **Run on a quiet host**: Ensure no builds, tests, or preview renders are competing for CPU. Confirm comparison CLIs (`claude`, `codex`, `omp`) are on `PATH` when refreshing the comparison table.

2. **Collect measurements**: Run the benchmark script to emit structured JSON to stdout:

   ```bash
   nix develop -c ./scripts/bench-footprint.nu --build --compare --criterion
   ```

   Update `docs/reference/core/performance.md` directly from the JSON output for the environment metadata, CLI comparison tables, and TUI frame-budget summary, and update the Criterion hot-path tables and workload descriptions in `docs/testing.md`.

3. **Check derived surfaces**:

   - `docs/assets/social-preview.svg`: update `<g id="metrics">` (1 decimal for MiB and ms, integer for µs, rounded `~<N>× smaller` ratio vs comparison CLIs) when headline numbers change noticeably.
   - `README.md` (`## Highlights`) and `website/src/pages/index.astro` (`Minimal Rust Core`): keep rounded order-of-magnitude claims linking to the performance reference, editing only if a rounded threshold changes.

4. **Visually inspect `docs/assets/social-preview.svg`**: Rasterize to a temporary PNG using system fonts, inspect with `read_file` to verify alignment and confirm no text clips against dividers or borders, and remove the temporary directory afterward (never commit raster exports):

   ```bash
   mkdir -p "${TMPDIR:-/tmp}/ox/bench"
   nix run nixpkgs#resvg -- docs/assets/social-preview.svg "${TMPDIR:-/tmp}/ox/bench/social-preview.png"
   ```

5. **Verify** (include the website build when `docs/` or `website/` changed):

   ```bash
   nix develop -c run-hooks
   pnpm --dir website build
   ```

[performance]: ../../../docs/reference/core/performance.md
[testing-benchmarks]: ../../../docs/testing.md#benchmarks
