#!/usr/bin/env nu

# Measure binary size, CLI startup latency, memory footprint, and optional Criterion hot-path
# benchmarks for `ox` and installed comparison CLIs.

const SCRIPT_DIR = path self "."
const BYTES_PER_MIB = 1048576.0
const KIB_PER_MIB = 1024.0
const COMPARE_TARGETS = ["claude" "codex" "omp"]

def resolve-binary [cmd: string]: nothing -> oneof<path, nothing> {
  let found = (which $cmd | where type == "external")
  if ($found | is-empty) {
    return null
  }

  mut current = ($found | get 0.path | path expand)

  for _ in 0..5 {
    let size = (try { ls $current | get 0.size | into int } catch { 0 })
    if $size <= 0 or $size > 4096 {
      break
    }

    let text = (try { open --raw $current | into string } catch { "" })
    if not ($text | str starts-with "#!") {
      break
    }

    let matches = (
      $text
      | lines
      | each {|line|
        let parsed = (
          $line
          | parse --regex r#'^\s*exec\s+(?:-a\s+\S+\s+)?(?:"([^"]+)"|'([^']+)'|(\S+))'#
        )
        if ($parsed | is-not-empty) {
          let row = ($parsed | get 0)
          [$row.capture0 $row.capture1 $row.capture2]
          | where { ($in | is-not-empty) }
          | get --optional 0
        } else {
          null
        }
      }
      | compact
    )
    if ($matches | is-empty) {
      break
    }

    let target = ($matches | last)
    if not ($target | path exists) {
      break
    }

    let resolved = ($target | path expand)
    if $resolved == $current {
      break
    }
    $current = $resolved
  }

  $current
}

def binary-size-mib [bin: path]: nothing -> float {
  let bytes = (ls $bin | get 0.size | into int)
  ($bytes / $BYTES_PER_MIB) | math round --precision 2
}

def version-string [bin: path]: nothing -> string {
  let res = (^$bin --version | complete)
  let raw = if ($res.stdout | str trim | is-not-empty) {
    $res.stdout
  } else {
    $res.stderr
  }

  let first_line = (
    $raw
    | lines
    | where { ($in | str trim | is-not-empty) }
    | get --optional 0
  )
  ($first_line | default "unknown" | str trim)
}

def percentile [sorted: list<float>, pct: float]: nothing -> float {
  let len = ($sorted | length)
  let rank = (($len * $pct / 100.0 | math ceil | into int) - 1)
  let idx = if $rank < 0 {
    0
  } else if $rank >= $len {
    $len - 1
  } else {
    $rank
  }
  $sorted | get $idx
}

def measure-startup [bin: path, runs: int]: nothing -> record<median_ms: float, p95_ms: float> {
  let samples = (
    1..$runs
    | each {
      let start = (date now)
      let _ = (^$bin --version | complete)
      let elapsed_ns = (((date now) - $start) | into int)
      ($elapsed_ns / 1_000_000.0)
    }
    | sort
  )

  {
    median_ms: ($samples | math median | math round --precision 2)
    p95_ms: (percentile $samples 95.0 | math round --precision 2)
  }
}

def parse-peak-rss-mib [stderr: string, os_name: string]: nothing -> oneof<float, nothing> {
  if $os_name == "macos" {
    let parsed = ($stderr | parse --regex '(?m)^\s*(\d+)\s+maximum resident set size\b')
    if ($parsed | is-empty) {
      null
    } else {
      let bytes = ($parsed | get 0.capture0 | into float)
      ($bytes / $BYTES_PER_MIB) | math round --precision 2
    }
  } else {
    let parsed = ($stderr | parse --regex '(?m)Maximum resident set size \(kbytes\):\s*(\d+)')
    if ($parsed | is-empty) {
      null
    } else {
      let kib = ($parsed | get 0.capture0 | into float)
      ($kib / $KIB_PER_MIB) | math round --precision 2
    }
  }
}

def measure-peak-rss [bin: path, samples: int]: nothing -> oneof<float, nothing> {
  if not ("/usr/bin/time" | path exists) {
    return null
  }

  let os_name = $nu.os-info.name
  let time_flag = if $os_name == "macos" { "-l" } else { "-v" }

  let values = (
    1..$samples
    | each {
      let res = (^/usr/bin/time $time_flag $bin --version | complete)
      parse-peak-rss-mib $res.stderr $os_name
    }
    | compact
    | sort
  )

  if ($values | is-empty) {
    null
  } else {
    $values | math median | math round --precision 2
  }
}

def measure-pty-idle-rss [
  bin: path
  args: list<string>
  wait_sec: float
]: nothing -> oneof<float, nothing> {
  if (which "python3" | is-empty) {
    return null
  }

  let py_code = ([
    "import fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time"
    "wait_sec = float(sys.argv[1])"
    "cmd = sys.argv[2:]"
    "master, slave = pty.openpty()"
    "fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 40, 120, 0, 0))"
    "env = os.environ.copy()"
    "env.setdefault('TERM', 'xterm-256color')"
    "proc = subprocess.Popen(cmd, stdin=slave, stdout=slave, stderr=slave, env=env, start_new_session=True)"
    "os.close(slave)"
    "replied = False"
    "buf = bytearray()"
    "deadline = time.monotonic() + wait_sec"
    "while time.monotonic() < deadline:"
    "    if proc.poll() is not None: break"
    "    r, _, _ = select.select([master], [], [], max(0.0, min(0.05, deadline - time.monotonic())))"
    "    if r:"
    "        try: chunk = os.read(master, 4096)"
    "        except OSError: break"
    "        if not chunk: break"
    "        buf.extend(chunk)"
    "        if not replied and b'\\x1b[c' in buf:"
    "            os.write(master, b'\\x1b[?0u\\x1b[?62c')"
    "            replied = True"
    "rss = ''"
    "if proc.poll() is None:"
    "    out = subprocess.run(['ps', '-o', 'rss=', '-p', str(proc.pid)], capture_output=True, text=True)"
    "    rss = out.stdout.strip()"
    "    try: os.killpg(proc.pid, signal.SIGTERM)"
    "    except ProcessLookupError: pass"
    "    try: proc.wait(timeout=2.0)"
    "    except subprocess.TimeoutExpired:"
    "        try: os.killpg(proc.pid, signal.SIGKILL)"
    "        except ProcessLookupError: pass"
    "        proc.wait(timeout=2.0)"
    "os.close(master)"
    "print(rss)"
  ] | str join "\n")

  let res = (
    ^python3
      -c $py_code
      ($wait_sec | into string)
      $bin
      ...$args
    | complete
  )
  let raw = ($res.stdout | str trim)
  if $res.exit_code != 0 or ($raw | is-empty) {
    return null
  }

  let kib = (try { $raw | into float } catch { return null })
  ($kib / $KIB_PER_MIB) | math round --precision 2
}

def measure-cli [
  name: string
  bin: path
  runs: int
  idle_args: oneof<list<string>, nothing>
]: nothing -> record {
  let startup = (measure-startup $bin $runs)
  let peak_rss = (measure-peak-rss $bin 5)
  let idle_rss = if $idle_args != null {
    measure-pty-idle-rss $bin $idle_args 1.5
  } else {
    null
  }

  {
    name: $name
    binary: $bin
    version: (version-string $bin)
    binary_mib: (binary-size-mib $bin)
    startup_median_ms: $startup.median_ms
    startup_p95_ms: $startup.p95_ms
    peak_rss_mib: $peak_rss
    idle_rss_mib: $idle_rss
  }
}

def format-ns [ns: float]: nothing -> string {
  if $ns < 1_000.0 {
    $"($ns | math round --precision 1) ns"
  } else if $ns < 1_000_000.0 {
    $"(($ns / 1_000.0) | math round --precision 2) µs"
  } else {
    $"(($ns / 1_000_000.0) | math round --precision 2) ms"
  }
}

def run-cargo [args: list<string>]: nothing -> nothing {
  let res = (^cargo ...$args | complete)
  if $res.exit_code != 0 {
    if ($res.stderr | is-not-empty) {
      print --stderr $res.stderr
    }
    error make { msg: $"cargo ($args | str join ' ') failed with exit code ($res.exit_code)" }
  }
}

def run-criterion-benches [repo_root: path]: nothing -> list<record> {
  run-cargo ["bench" "-p" "ox-core" "--bench" "hot_paths"]
  run-cargo ["bench" "-p" "ox-tui" "--bench" "render"]

  let criterion_dir = ($repo_root | path join "target/criterion")
  let estimate_files = (
    glob ($criterion_dir | path join "ox_*/*/new/estimates.json")
    | sort
  )

  $estimate_files
  | each {|file|
    let meta = (open ($file | path dirname | path join "benchmark.json"))
    let data = (open $file)
    let median_ns = ($data.median.point_estimate | into float)

    {
      group: $meta.group_id
      name: $meta.function_id
      median_ns: ($median_ns | math round --precision 2)
      median_human: (format-ns $median_ns)
    }
  }
  | sort-by group name
}

def collect-env-info []: nothing -> record {
  let os_name = $nu.os-info.name
  let arch = (^uname -m | str trim)
  let os_label = if $os_name == "macos" {
    let prod = (^sw_vers -productName | str trim)
    let ver = (^sw_vers -productVersion | str trim)
    let build = (^sw_vers -buildVersion | str trim)
    $"($prod) ($ver) \(($build)\)"
  } else {
    (^uname -sr | str trim)
  }

  let cpu = if $os_name == "macos" {
    (^sysctl -n machdep.cpu.brand_string | str trim)
  } else {
    let line = (
      try {
        open --raw "/proc/cpuinfo"
        | lines
        | where { ($in | str starts-with "model name") }
        | first
      } catch {
        null
      }
    )
    if $line != null {
      $line | split row ":" | get 1 | str trim
    } else {
      $arch
    }
  }

  let cores = if $os_name == "macos" {
    (^sysctl -n hw.ncpu | str trim | into int)
  } else {
    (^nproc | str trim | into int)
  }

  {
    date: (date now | format date "%Y-%m-%d")
    os: $os_label
    arch: $arch
    cpu: $cpu
    cores: $cores
    rustc: (^rustc --version | str trim)
  }
}

def format-opt [val: oneof<float, nothing>, suffix: string]: nothing -> string {
  if $val == null {
    "n/a"
  } else {
    $"($val) ($suffix)"
  }
}

def render-markdown [report: record]: nothing -> string {
  let env_info = $report.environment
  mut sections = [
    "## Environment"
    ""
    $"- **Date**: ($env_info.date)"
    $"- **Hardware**: ($env_info.cpu) \(($env_info.cores) cores, ($env_info.arch)\)"
    $"- **OS**: ($env_info.os)"
    $"- **Toolchain**: `($env_info.rustc)`"
    ""
    "## CLI Footprint and Startup"
    ""
    "| CLI | Version | Binary Size | `--version` Median | `--version` p95 | `--version` Peak RSS | Idle PTY RSS |"
    "| --- | --- | ---: | ---: | ---: | ---: | ---: |"
  ]

  for row in $report.targets {
    let peak = (format-opt $row.peak_rss_mib "MiB")
    let idle = (format-opt $row.idle_rss_mib "MiB")
    $sections = (
      $sections
      | append $"| `($row.name)` | `($row.version)` | ($row.binary_mib) MiB | ($row.startup_median_ms) ms | ($row.startup_p95_ms) ms | ($peak) | ($idle) |"
    )
  }

  if ($report.criterion | is-not-empty) {
    $sections = (
      $sections
      | append [
        ""
        "## Criterion Hot-Path Benchmarks"
        ""
        "| Group | Benchmark | Median |"
        "| --- | --- | ---: |"
      ]
    )
    for bench in $report.criterion {
      $sections = (
        $sections
        | append $"| `($bench.group)` | `($bench.name)` | ($bench.median_human) |"
      )
    }
  }

  $sections | str join "\n"
}

# Measure `ox` binary size, startup latency, memory footprint, and optional Criterion hot paths.
def main [
  --build # Rebuild `target/release/ox` before measuring
  --runs (-n): int = 20 # Number of `--version` invocations for startup timing
  --compare # Compare against installed `claude`, `codex`, and `omp` binaries on PATH
  --criterion # Run `ox-core` and `ox-tui` Criterion benchmarks and summarize medians
  --json # Print structured JSON
]: nothing -> nothing {
  if $runs < 1 {
    error make { msg: "--runs must be at least 1" }
  }

  let repo_root = ($SCRIPT_DIR | path dirname)
  cd $repo_root

  let ox_bin = ($repo_root | path join "target/release/ox")
  if $build or not ($ox_bin | path exists) {
    run-cargo ["build" "--release" "-p" "ox"]
  }

  mut targets = [(measure-cli "ox" $ox_bin $runs ["--no-session" "--model" "claude-sonnet-4-5" "--trust"])]

  if $compare {
    for name in $COMPARE_TARGETS {
      let resolved = (resolve-binary $name)
      if $resolved != null {
        $targets = ($targets | append (measure-cli $name $resolved $runs null))
      }
    }
  }

  let criterion = if $criterion {
    run-criterion-benches $repo_root
  } else {
    []
  }

  let report = {
    environment: (collect-env-info)
    runs: $runs
    targets: $targets
    criterion: $criterion
  }

  if $json {
    print ($report | to json)
  } else {
    print (render-markdown $report)
  }
}
