---
name: benchmarks
description: Run footprint, startup, RSS, and Criterion benchmarks for ox and refresh published benchmark surfaces (docs/reference/core/performance.md, docs/assets/social-preview.svg, and rounded headline claims when thresholds shift). Use after performance optimizations affecting binary size, startup latency, memory footprint, or hot-path rendering/parsing, or whenever updating published benchmarks or social-preview metrics.
on_files: docs/reference/core/performance.md, docs/assets/social-preview.svg, scripts/bench-footprint.py, scripts/templates/performance.md.j2, crates/*/benches/*.rs
---

# Benchmarks

Measure `ox` binary size, startup latency, memory footprint, and Criterion hot paths with `scripts/bench-footprint.py` (rendering `scripts/templates/performance.md.j2`), keeping [`docs/reference/core/performance.md`](../../../docs/reference/core/performance.md) as the single home for exact numbers, environment, and methodology (see [`docs/testing.md`](../../../docs/testing.md#benchmarks) for Criterion baselines and CI).

## When to Run

- After performance optimizations or dependency / profile changes affecting binary size, startup latency, idle RSS, or Criterion hot paths.
- Before a release or when refreshing comparison CLI versions.
- When editing `docs/reference/core/performance.md`, `docs/assets/social-preview.svg`, or `scripts/templates/performance.md.j2`.

## Workflow

1. **Run on a quiet host**: Ensure no builds, tests, or preview renders are competing for CPU. Confirm comparison CLIs (`claude`, `codex`, `omp`) are on `PATH` when refreshing the comparison table.

2. **Collect measurements and update `docs/reference/core/performance.md`**:

   ```bash
   nix develop -c ./scripts/bench-footprint.py --build --compare --criterion --write
   ```

   Pass `--json` for structured output without writing, or omit `--write` to print Markdown to stdout. Add workload descriptions for any new Criterion benchmarks in `scripts/bench-footprint.py`.

3. **Check derived surfaces**:

   - `docs/assets/social-preview.svg`: update `<g id="metrics">` (1 decimal for MiB and ms, integer for µs, rounded `~<N>× smaller` ratio vs comparison CLIs) when headline numbers change noticeably.
   - `README.md` (`## Highlights`) and `website/src/content/docs/index.mdx` (`Minimal Rust Core`): keep rounded order-of-magnitude claims linking to `docs/reference/core/performance.md`, editing only if a rounded threshold changes.

4. **Visually inspect `docs/assets/social-preview.svg`**: Rasterize to a temporary PNG without `--skip-system-fonts`, inspect with `read_file` to verify alignment and confirm no text clips against dividers or borders, and delete `/tmp/social-preview.png` afterward (never commit raster exports):

   ```bash
   nix run nixpkgs#resvg -- docs/assets/social-preview.svg /tmp/social-preview.png
   ```

5. **Verify**: Run `nix develop -c run-hooks` (which formats generated Markdown tables), plus `pnpm --dir website build` if `docs/` or `website/` changed.
