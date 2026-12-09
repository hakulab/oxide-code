#!/usr/bin/env python3
"""Measure binary size, startup latency, RSS, and Criterion benchmarks for ox."""

from __future__ import annotations

import argparse
import contextlib
import fcntl
import json
import math
import os
import platform
import pty
import re
import select
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import termios
import time
from dataclasses import asdict, dataclass
from datetime import datetime
from pathlib import Path

from jinja2 import Environment, FileSystemLoader, select_autoescape


SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
TEMPLATE_DIR = SCRIPT_DIR / 'templates'
PERFORMANCE_DOC = REPO_ROOT / 'docs' / 'reference' / 'core' / 'performance.md'

BYTES_PER_MIB = 1_048_576.0
KIB_PER_MIB = 1_024.0
COMPARE_TARGETS = ('claude', 'codex', 'omp')
OX_IDLE_ARGS = ('--no-session', '--model', 'claude-sonnet-5-5', '--trust')

PTY_ROWS = 40
PTY_COLS = 120
DA1_QUERY = b'\x1b[c'
DA1_REPLY = b'\x1b[?0u\x1b[?62c'
POLL_SLICE_SEC = 0.05
SHUTDOWN_TIMEOUT_SEC = 2.0

EXEC_RE = re.compile(r'^\s*exec\s+(?:-a\s+\S+\s+)?(?:"([^"]+)"|\'([^\']+)\'|(\S+))')
MACOS_RSS_RE = re.compile(r'(?m)^\s*(\d+)\s+maximum resident set size\b')
LINUX_RSS_RE = re.compile(r'(?m)Maximum resident set size \(kbytes\):\s*(\d+)')

CLI_RUNTIMES: dict[str, str] = {
    'ox': 'Native Rust (LTO, stripped)',
    'claude': 'Bundled Bun executable',
    'codex': 'Native binary',
    'omp': 'Bundled Bun executable',
}

CRITERION_WORKLOADS: dict[tuple[str, str], str] = {
    (
        'ox_core/compaction',
        'allocate_fair_budgets_64',
    ): 'Fair budget allocation across 64 items',
    (
        'ox_core/frontmatter',
        'skill_parse',
    ): 'Parse a `SKILL.md` frontmatter header and body',
    ('ox_core/compaction', 'truncate_chars_with_marker'): (
        'UTF-8 character-safe truncation with marker'
    ),
    ('ox_core/compaction', 'find_cut_point_48_msgs'): (
        'Locate compaction cut boundary in a 48-message session'
    ),
    ('ox_core/compaction', 'parse_compaction_summary'): (
        'Parse compaction summary XML, file lists, and archive pointer'
    ),
    ('ox_core/catalog', 'builtin'): 'Construct the built-in model catalog',
    (
        'ox_core/catalog',
        'from_toml_16_models',
    ): 'Parse a 16-model TOML catalog definition',
    ('ox_core/sse', 'openai_responses_64b_chunks'): (
        'Parse an OpenAI Responses SSE stream in 64-byte chunks'
    ),
    ('ox_core/sse', 'anthropic_messages_64b_chunks'): (
        'Parse an Anthropic Messages SSE stream in 64-byte chunks'
    ),
    ('ox_tui/markdown', 'render_markdown_incremental_warm'): (
        'Warm incremental Markdown cache hit'
    ),
    ('ox_tui/ui', 'render_populated_transcript_120x40'): (
        'Full Ratatui frame draw on a populated 4-turn transcript (120x40)'
    ),
    ('ox_tui/svg', 'buffer_to_svg_120x40'): 'Render a 120x40 Ratatui buffer to SVG',
    ('ox_tui/markdown', 'render_markdown_multi_block'): (
        'Cold full Markdown parse with GFM table and `syntect` Rust highlighting'
    ),
}


@dataclass(frozen=True)
class EnvInfo:
    date: str
    commit: str
    os: str
    arch: str
    cpu: str
    cores: int
    rustc: str


@dataclass(frozen=True)
class CliResult:
    name: str
    binary: str
    version: str
    runtime: str
    binary_mib: float
    startup_median_ms: float
    startup_p95_ms: float
    peak_rss_mib: float | None
    idle_rss_mib: float | None


@dataclass(frozen=True)
class CriterionResult:
    group: str
    name: str
    workload: str
    median_ns: float
    median_human: str


@dataclass(frozen=True)
class BenchmarkReport:
    environment: EnvInfo
    runs: int
    targets: list[CliResult]
    criterion: list[CriterionResult]


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)

    ox_bin = REPO_ROOT / 'target' / 'release' / 'ox'
    if args.build or not ox_bin.exists():
        run_cargo(['build', '--release', '-p', 'ox'], cwd=REPO_ROOT)

    targets = [measure_cli('ox', ox_bin, args.runs, OX_IDLE_ARGS)]
    if args.compare:
        for name in COMPARE_TARGETS:
            resolved = resolve_binary(name)
            if resolved is not None:
                targets.append(measure_cli(name, resolved, args.runs, None))

    criterion = run_criterion_benches(REPO_ROOT) if args.criterion else []

    report = BenchmarkReport(
        environment=collect_env_info(REPO_ROOT),
        runs=args.runs,
        targets=targets,
        criterion=criterion,
    )

    if args.json:
        print(json.dumps(asdict(report), indent=2))
        return 0

    rendered = render_markdown(report)
    if args.write:
        PERFORMANCE_DOC.write_text(rendered, encoding='utf-8')
        print(f'Wrote {PERFORMANCE_DOC.relative_to(REPO_ROOT)}', file=sys.stderr)
    else:
        sys.stdout.write(rendered)
    return 0


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            'Measure ox binary size, startup latency, memory footprint, and optional '
            'Criterion hot-path benchmarks.'
        ),
    )
    parser.add_argument(
        '--build',
        action='store_true',
        help='Rebuild target/release/ox before measuring.',
    )
    parser.add_argument(
        '-n',
        '--runs',
        type=int,
        default=20,
        help='Number of --version invocations for startup timing (default: 20).',
    )
    parser.add_argument(
        '--compare',
        action='store_true',
        help='Compare against installed claude, codex, and omp binaries on PATH.',
    )
    parser.add_argument(
        '--criterion',
        action='store_true',
        help='Run ox-core and ox-tui Criterion benchmarks and summarize medians.',
    )
    parser.add_argument(
        '--json',
        action='store_true',
        help='Print structured JSON.',
    )
    parser.add_argument(
        '--write',
        action='store_true',
        help=(
            'Write the rendered Markdown report to docs/reference/core/performance.md.'
        ),
    )

    args = parser.parse_args(argv)
    if args.runs < 1:
        parser.error('--runs must be at least 1')
    if args.write and args.json:
        parser.error('--write cannot be combined with --json')
    if args.write and not args.criterion:
        parser.error('--write requires --criterion so Criterion tables are not omitted')
    return args


def resolve_binary(cmd: str) -> Path | None:
    found = shutil.which(cmd)
    if found is None:
        return None

    current = Path(found).resolve()
    for _ in range(6):
        try:
            size = current.stat().st_size
        except OSError:
            break
        if size <= 0 or size > 4096:
            break

        try:
            text = current.read_text(encoding='utf-8')
        except OSError, UnicodeDecodeError:
            break
        if not text.startswith('#!'):
            break

        target_str: str | None = None
        for line in text.splitlines():
            match = EXEC_RE.match(line)
            if match is not None:
                target_str = next((group for group in match.groups() if group), None)
        if target_str is None:
            break

        target = Path(target_str)
        if not target.exists():
            break

        resolved = target.resolve()
        if resolved == current:
            break
        current = resolved

    return current


def measure_cli(
    name: str,
    binary: Path,
    runs: int,
    idle_args: tuple[str, ...] | None,
) -> CliResult:
    startup_median_ms, startup_p95_ms = measure_startup(binary, runs)
    peak_rss_mib = measure_peak_rss(binary, samples=5)
    idle_rss_mib = (
        measure_pty_idle_rss(binary, idle_args, wait_sec=1.5)
        if idle_args is not None
        else None
    )

    return CliResult(
        name=name,
        binary=str(binary),
        version=version_string(binary),
        runtime=CLI_RUNTIMES.get(name, 'Native binary'),
        binary_mib=binary_size_mib(binary),
        startup_median_ms=startup_median_ms,
        startup_p95_ms=startup_p95_ms,
        peak_rss_mib=peak_rss_mib,
        idle_rss_mib=idle_rss_mib,
    )


def binary_size_mib(binary: Path) -> float:
    return round(binary.stat().st_size / BYTES_PER_MIB, 2)


def version_string(binary: Path) -> str:
    result = subprocess.run(
        [str(binary), '--version'],
        capture_output=True,
        text=True,
        check=False,
    )
    raw = result.stdout if result.stdout.strip() else result.stderr
    for line in raw.splitlines():
        stripped = line.strip()
        if stripped:
            return stripped
    return 'unknown'


def measure_startup(binary: Path, runs: int) -> tuple[float, float]:
    samples: list[float] = []
    for _ in range(runs):
        start_ns = time.perf_counter_ns()
        subprocess.run(
            [str(binary), '--version'],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        elapsed_ms = (time.perf_counter_ns() - start_ns) / 1_000_000.0
        samples.append(elapsed_ms)

    samples.sort()
    return (
        round(statistics.median(samples), 2),
        round(percentile(samples, 95.0), 2),
    )


def percentile(sorted_samples: list[float], pct: float) -> float:
    length = len(sorted_samples)
    rank = math.ceil(length * pct / 100.0) - 1
    idx = max(0, min(length - 1, rank))
    return sorted_samples[idx]


def measure_peak_rss(binary: Path, samples: int = 5) -> float | None:
    time_bin = Path('/usr/bin/time')
    if not time_bin.exists():
        return None

    is_macos = sys.platform == 'darwin'
    time_flag = '-l' if is_macos else '-v'

    values: list[float] = []
    for _ in range(samples):
        result = subprocess.run(
            [str(time_bin), time_flag, str(binary), '--version'],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        rss_mib = parse_peak_rss_mib(result.stderr, is_macos=is_macos)
        if rss_mib is not None:
            values.append(rss_mib)

    if not values:
        return None
    return round(statistics.median(values), 2)


def parse_peak_rss_mib(stderr: str, *, is_macos: bool) -> float | None:
    if is_macos:
        match = MACOS_RSS_RE.search(stderr)
        if match is None:
            return None
        return float(match.group(1)) / BYTES_PER_MIB

    match = LINUX_RSS_RE.search(stderr)
    if match is None:
        return None
    return float(match.group(1)) / KIB_PER_MIB


def measure_pty_idle_rss(
    binary: Path,
    args: tuple[str, ...],
    wait_sec: float = 1.5,
) -> float | None:
    master, slave = pty.openpty()
    proc: subprocess.Popen[bytes] | None = None
    try:
        try:
            try:
                fcntl.ioctl(
                    slave,
                    termios.TIOCSWINSZ,
                    struct.pack('HHHH', PTY_ROWS, PTY_COLS, 0, 0),
                )
                env = os.environ.copy()
                env.setdefault('TERM', 'xterm-256color')
                proc = subprocess.Popen(
                    [str(binary), *args],
                    stdin=slave,
                    stdout=slave,
                    stderr=slave,
                    env=env,
                    start_new_session=True,
                )
            finally:
                os.close(slave)

            drain_pty_until_deadline(master, proc, time.monotonic() + wait_sec)

            if proc.poll() is not None:
                return None

            kib = sample_rss_kib(proc.pid)
            if kib is None:
                return None
            return round(kib / KIB_PER_MIB, 2)
        finally:
            if proc is not None and proc.poll() is None:
                terminate_process_group(proc)
    finally:
        os.close(master)


def drain_pty_until_deadline(
    master: int,
    proc: subprocess.Popen[bytes],
    deadline: float,
) -> None:
    replied = False
    buf = bytearray()

    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or proc.poll() is not None:
            return

        readable, _, _ = select.select([master], [], [], min(POLL_SLICE_SEC, remaining))
        if not readable:
            continue

        try:
            chunk = os.read(master, 4096)
        except OSError:
            return

        if not chunk:
            return

        buf.extend(chunk)
        if not replied and DA1_QUERY in buf:
            os.write(master, DA1_REPLY)
            replied = True


def sample_rss_kib(pid: int) -> float | None:
    result = subprocess.run(
        ['ps', '-o', 'rss=', '-p', str(pid)],
        capture_output=True,
        text=True,
        check=False,
    )
    raw = result.stdout.strip()
    if result.returncode != 0 or not raw:
        return None
    try:
        return float(raw)
    except ValueError:
        return None


def terminate_process_group(proc: subprocess.Popen[bytes]) -> None:
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError, PermissionError:
        return

    try:
        proc.wait(timeout=SHUTDOWN_TIMEOUT_SEC)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError, PermissionError:
            return
        with contextlib.suppress(subprocess.TimeoutExpired):
            proc.wait(timeout=SHUTDOWN_TIMEOUT_SEC)


def run_cargo(args: list[str], *, cwd: Path) -> None:
    result = subprocess.run(
        ['cargo', *args],
        cwd=cwd,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        if result.stderr:
            sys.stderr.write(result.stderr)
        joined = ' '.join(args)
        raise SystemExit(f'cargo {joined} failed with exit code {result.returncode}')


def run_criterion_benches(repo_root: Path) -> list[CriterionResult]:
    started_at = time.time()
    run_cargo(['bench', '-p', 'ox-core', '--bench', 'hot_paths'], cwd=repo_root)
    run_cargo(['bench', '-p', 'ox-tui', '--bench', 'render'], cwd=repo_root)

    criterion_dir = repo_root / 'target' / 'criterion'
    estimate_files = sorted(criterion_dir.glob('ox_*/*/new/estimates.json'))

    results: list[CriterionResult] = []
    for estimate_file in estimate_files:
        if estimate_file.stat().st_mtime < started_at - 1.0:
            continue
        meta = json.loads(
            (estimate_file.parent / 'benchmark.json').read_text(encoding='utf-8')
        )
        data = json.loads(estimate_file.read_text(encoding='utf-8'))
        group = str(meta['group_id'])
        name = str(meta['function_id'])
        median_ns = float(data['median']['point_estimate'])
        workload = CRITERION_WORKLOADS.get((group, name), name.replace('_', ' '))
        results.append(
            CriterionResult(
                group=group,
                name=name,
                workload=workload,
                median_ns=round(median_ns, 2),
                median_human=format_ns(median_ns),
            ),
        )

    results.sort(key=lambda item: (item.group, item.median_ns, item.name))
    return results


def format_ns(ns: float) -> str:
    if ns < 1_000.0:
        return f'{ns:.1f} ns'
    if ns < 1_000_000.0:
        return f'{ns / 1_000.0:.2f} µs'
    return f'{ns / 1_000_000.0:.2f} ms'


def collect_env_info(repo_root: Path) -> EnvInfo:
    arch = platform.machine()
    if sys.platform == 'darwin':
        prod = run_capture(['sw_vers', '-productName']) or 'macOS'
        ver = run_capture(['sw_vers', '-productVersion']) or ''
        build = run_capture(['sw_vers', '-buildVersion']) or ''
        os_label = f'{prod} {ver} (`{build}`)'.strip()
        cpu = run_capture(['sysctl', '-n', 'machdep.cpu.brand_string']) or arch
        cores_str = run_capture(['sysctl', '-n', 'hw.ncpu'])
        cores = (
            int(cores_str)
            if cores_str and cores_str.isdigit()
            else (os.cpu_count() or 1)
        )
    else:
        os_label = f'{platform.system()} {platform.release()}'
        cpu = read_linux_cpu_model() or arch
        cores = os.cpu_count() or 1

    commit = (
        run_capture(['git', 'rev-parse', '--short', 'HEAD'], cwd=repo_root) or 'unknown'
    )
    rustc = run_capture(['rustc', '--version']) or 'unknown'

    return EnvInfo(
        date=datetime.now().strftime('%Y-%m-%d'),
        commit=commit,
        os=os_label,
        arch=arch,
        cpu=cpu,
        cores=cores,
        rustc=rustc,
    )


def run_capture(cmd: list[str], *, cwd: Path | None = None) -> str | None:
    try:
        result = subprocess.run(
            cmd,
            cwd=cwd,
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return None
    if result.returncode != 0:
        return None
    output = result.stdout.strip()
    return output or None


def read_linux_cpu_model() -> str | None:
    cpuinfo = Path('/proc/cpuinfo')
    if not cpuinfo.exists():
        return None
    try:
        for line in cpuinfo.read_text(encoding='utf-8', errors='ignore').splitlines():
            if line.startswith('model name'):
                _, _, value = line.partition(':')
                if value.strip():
                    return value.strip()
    except OSError:
        return None
    return None


def render_markdown(report: BenchmarkReport) -> str:
    env = Environment(
        loader=FileSystemLoader(TEMPLATE_DIR),
        autoescape=select_autoescape(),
        trim_blocks=True,
        lstrip_blocks=True,
        keep_trailing_newline=True,
    )
    env.filters['opt_mib'] = lambda val: 'n/a' if val is None else f'{val:.2f} MiB'
    env.filters['mib'] = lambda val: f'{val:.2f} MiB'
    env.filters['ms'] = lambda val: f'{val:.2f} ms'

    ox_core_benches = sorted(
        (item for item in report.criterion if item.group.startswith('ox_core/')),
        key=lambda item: (item.median_ns, item.name),
    )
    ox_tui_benches = sorted(
        (item for item in report.criterion if item.group.startswith('ox_tui/')),
        key=lambda item: (item.median_ns, item.name),
    )
    frame_draw_bench = next(
        (
            item
            for item in ox_tui_benches
            if item.name == 'render_populated_transcript_120x40'
        ),
        None,
    )
    warm_markdown_bench = next(
        (
            item
            for item in ox_tui_benches
            if item.name == 'render_markdown_incremental_warm'
        ),
        None,
    )

    template = env.get_template('performance.md.j2')
    return template.render(
        environment=report.environment,
        runs=report.runs,
        targets=report.targets,
        ox_core_benches=ox_core_benches,
        ox_tui_benches=ox_tui_benches,
        frame_draw_bench=frame_draw_bench,
        warm_markdown_bench=warm_markdown_bench,
    )


if __name__ == '__main__':
    raise SystemExit(main())
