#!/usr/bin/env nu

# Measure ox binary size, startup latency, memory footprint, and optional Criterion hot-path
# benchmarks, printing structured JSON to stdout.

const SCRIPT_DIR = path self "."
const BYTES_PER_MIB = 1048576.0
const KIB_PER_MIB = 1024.0
const COMPARE_TARGETS = ["claude" "codex" "omp"]
const OX_IDLE_ARGS = ["--no-session" "--model" "claude-sonnet-5-5" "--trust"]

# Run a cargo command inside `cwd` and fail with its stderr if it exits nonzero.
def run-cargo [
  args: list<string>
  cwd: path
]: nothing -> nothing {
  let result = (
    do {
      cd $cwd
      ^cargo ...$args | complete
    }
  )

  if $result.exit_code != 0 {
    if ($result.stderr | is-not-empty) {
      print --stderr --no-newline $result.stderr
    }
    let joined = ($args | str join " ")
    error make {msg: $"cargo ($joined) failed with exit code ($result.exit_code)"}
  }
}

# Resolve a binary on PATH, following symlinks and up to 6 shell wrapper scripts.
def resolve-binary [cmd: string]: nothing -> oneof<path, nothing> {
  let found = (which $cmd | where type == "external" | get -o 0.path)
  if $found == null {
    return null
  }

  let exec_re = r#'^\s*exec\s+(?:-a\s+\S+\s+)?(?:"(?<dq>[^"]+)"|'(?<sq>[^']+)'|(?<bare>\S+))'#
  mut current = ($found | path expand)

  for _ in 0..<6 {
    let size = (try { ls --all $current | get 0.size | into int } catch { 0 })
    if $size <= 0 or $size > 4096 {
      break
    }

    let text = (try { open --raw $current | into string } catch { null })
    if $text == null or not ($text | str starts-with "#!") {
      break
    }

    mut target_str: oneof<string, nothing> = null
    for line in ($text | lines) {
      let parsed = ($line | parse --regex $exec_re)
      if ($parsed | is-not-empty) {
        let row = ($parsed | first)
        let candidate = (
          [$row.dq $row.sq $row.bare]
          | where { ($in | is-not-empty) }
          | get -o 0
        )
        if $candidate != null {
          $target_str = $candidate
        }
      }
    }

    if $target_str == null or not ($target_str | path exists) {
      break
    }

    let resolved = ($target_str | path expand)
    if $resolved == $current {
      break
    }
    $current = $resolved
  }

  $current
}

def binary-size-mib [binary: path]: nothing -> float {
  let bytes = (ls --all $binary | get 0.size | into int)
  ($bytes / $BYTES_PER_MIB) | math round --precision 2
}

def version-string [binary: path]: nothing -> string {
  let result = (^$binary --version | complete)
  let raw = if ($result.stdout | str trim | is-not-empty) {
    $result.stdout
  } else {
    $result.stderr
  }

  $raw
  | lines
  | each { $in | str trim }
  | where { ($in | is-not-empty) }
  | get -o 0
  | default "unknown"
}

def percentile [
  sorted_samples: list<float>
  pct: float
]: nothing -> float {
  let length = ($sorted_samples | length)
  let rank = ((($length * $pct / 100.0) | math ceil | into int) - 1)
  let idx = if $rank < 0 {
    0
  } else if $rank >= $length {
    $length - 1
  } else {
    $rank
  }
  $sorted_samples | get $idx
}

def measure-startup [
  binary: path
  runs: int
]: nothing -> record<median_ms: float, p95_ms: float> {
  let samples = (
    0..<$runs
    | each {
      let start = (date now)
      ^$binary --version | complete | ignore
      ((date now) - $start) / 1ms
    }
    | sort
  )

  {
    median_ms: ($samples | math median | math round --precision 2)
    p95_ms: (percentile $samples 95.0 | math round --precision 2)
  }
}

def parse-peak-rss-mib [
  stderr: string
  is_macos: bool
]: nothing -> oneof<float, nothing> {
  if $is_macos {
    let parsed = ($stderr | parse --regex '(?m)^\s*(?<val>\d+)\s+maximum resident set size\b')
    if ($parsed | is-empty) {
      return null
    }
    (($parsed | first | get val | into float) / $BYTES_PER_MIB)
  } else {
    let parsed = ($stderr | parse --regex '(?m)Maximum resident set size \(kbytes\):\s*(?<val>\d+)')
    if ($parsed | is-empty) {
      return null
    }
    (($parsed | first | get val | into float) / $KIB_PER_MIB)
  }
}

def measure-peak-rss [
  binary: path
  samples: int = 5
]: nothing -> oneof<float, nothing> {
  if not ("/usr/bin/time" | path exists) {
    return null
  }

  let is_macos = ($nu.os-info.name == "macos")
  let time_flag = if $is_macos { "-l" } else { "-v" }

  let values = (
    0..<$samples
    | each {
      let result = (^/usr/bin/time $time_flag $binary --version | complete)
      parse-peak-rss-mib $result.stderr $is_macos
    }
    | where { $in != null }
  )

  if ($values | is-empty) {
    return null
  }

  $values | math median | math round --precision 2
}

def shell-quote [value: string]: nothing -> string {
  let escaped = ($value | str replace --all "'" "'\\''")
  $"'($escaped)'"
}

# Launch `binary` in a PTY via `script`, sample RSS after `wait_sec` seconds, and clean up.
def measure-pty-idle-rss [
  binary: path
  args: list<string>
  wait_sec: int = 2
]: nothing -> oneof<float, nothing> {
  let is_macos = ($nu.os-info.name == "macos")
  let linux_cmd = "exec " + (
    [$binary ...$args] | each { shell-quote ($in | into string) } | str join " "
  )

  let probe = r#'
    is_macos="$1"
    wait_sec="$2"
    linux_cmd="$3"
    shift 3

    child_pid=""
    script_pid=""
    cleaned=0

    cleanup() {
      [ "$cleaned" -eq 1 ] && return
      cleaned=1
      if [ -n "$script_pid" ]; then
        if [ -z "$child_pid" ]; then
          child_pid="$(ps -eo pid=,ppid= | awk -v p="$script_pid" '$2 == p { print $1; exit }')"
        fi
        if [ -n "$child_pid" ]; then
          kill -TERM "$child_pid" 2>/dev/null || true
        fi
        kill -TERM "$script_pid" 2>/dev/null || true
        sleep 0.2
        if [ -n "$child_pid" ]; then
          kill -KILL "$child_pid" 2>/dev/null || true
        fi
        kill -KILL "$script_pid" 2>/dev/null || true
        wait "$script_pid" 2>/dev/null || true
      fi
    }

    if [ "$is_macos" = "true" ]; then
      TERM=xterm-256color script -q /dev/null "$@" </dev/null >/dev/null 2>&1 &
    else
      SHELL=/bin/sh TERM=xterm-256color script -q -c "$linux_cmd" /dev/null </dev/null >/dev/null 2>&1 &
    fi
    script_pid=$!
    trap cleanup EXIT INT TERM

    sleep "$wait_sec"

    child_pid="$(ps -eo pid=,ppid= | awk -v p="$script_pid" '$2 == p { print $1; exit }')"
    rss=""
    if [ -n "$child_pid" ]; then
      rss="$(ps -o rss= -p "$child_pid" 2>/dev/null | tr -d ' ')"
    fi

    cleanup
    printf "%s\n" "$rss"
  '#

  let result = (
    ^/bin/sh -c $probe "_" ($is_macos | into string) ($wait_sec | into string) $linux_cmd $binary ...$args
    | complete
  )
  let raw = ($result.stdout | str trim)
  if ($raw | is-empty) {
    return null
  }

  let kib = (try { $raw | into float } catch { null })
  if $kib == null {
    return null
  }
  ($kib / $KIB_PER_MIB) | math round --precision 2
}

def measure-cli [
  name: string
  binary: path
  runs: int
  idle_args: oneof<list<string>, nothing>
]: nothing -> record {
  let startup = (measure-startup $binary $runs)
  let peak_rss_mib = (measure-peak-rss $binary)
  let idle_rss_mib = if $idle_args != null {
    measure-pty-idle-rss $binary $idle_args
  } else {
    null
  }

  {
    name: $name
    binary: ($binary | into string)
    version: (version-string $binary)
    binary_mib: (binary-size-mib $binary)
    startup_median_ms: $startup.median_ms
    startup_p95_ms: $startup.p95_ms
    peak_rss_mib: $peak_rss_mib
    idle_rss_mib: $idle_rss_mib
  }
}

def format-ns [ns: float]: nothing -> string {
  if $ns < 1000.0 {
    $"($ns | math round --precision 1 | into string) ns"
  } else if $ns < 1000000.0 {
    $"($ns / 1000.0 | math round --precision 2 | into string) µs"
  } else {
    $"($ns / 1000000.0 | math round --precision 2 | into string) ms"
  }
}

def run-criterion-benches [repo_root: path]: nothing -> list<record> {
  let started_at = ((date now) - 1sec)
  run-cargo ["bench" "-p" "ox-core" "--bench" "hot_paths"] $repo_root
  run-cargo ["bench" "-p" "ox-tui" "--bench" "render"] $repo_root

  let pattern = ($repo_root | path join "target/criterion/ox_*/*/new/estimates.json")
  let estimate_files = (glob $pattern | sort)

  $estimate_files
  | where { (ls --all $in | get 0.modified) >= $started_at }
  | each {|estimate_file|
    let bench_dir = ($estimate_file | path dirname)
    let meta = (open ($bench_dir | path join "benchmark.json"))
    let data = (open $estimate_file)
    let median_ns = ($data.median.point_estimate | into float)

    {
      group: ($meta.group_id | into string)
      name: ($meta.function_id | into string)
      median_ns: ($median_ns | math round --precision 2)
      median_human: (format-ns $median_ns)
    }
  }
  | sort-by group median_ns name
}

def run-capture [
  cmd: string
  args: list<string>
  cwd?: path
]: nothing -> oneof<string, nothing> {
  let result = (
    try {
      if $cwd != null {
        cd $cwd
        ^$cmd ...$args | complete
      } else {
        ^$cmd ...$args | complete
      }
    } catch {
      return null
    }
  )

  if $result.exit_code != 0 {
    return null
  }
  let output = ($result.stdout | str trim)
  if ($output | is-empty) {
    null
  } else {
    $output
  }
}

def read-linux-cpu-model []: nothing -> oneof<string, nothing> {
  if not ("/proc/cpuinfo" | path exists) {
    return null
  }

  let text = (try { open --raw "/proc/cpuinfo" | into string } catch { return null })
  let line = (
    $text
    | lines
    | where { $in | str starts-with "model name" }
    | get -o 0
  )
  if $line == null {
    return null
  }

  let value = ($line | split row --number 2 ":" | get -o 1 | default "" | str trim)
  if ($value | is-empty) {
    null
  } else {
    $value
  }
}

def collect-env-info [repo_root: path]: nothing -> record {
  let arch = (run-capture "uname" ["-m"] | default $nu.os-info.arch)

  let host = if $nu.os-info.name == "macos" {
    let prod = (run-capture "sw_vers" ["-productName"] | default "macOS")
    let ver = (run-capture "sw_vers" ["-productVersion"] | default "")
    let build = (run-capture "sw_vers" ["-buildVersion"] | default "")
    let os_label = if ($build | is-not-empty) {
      $"($prod) ($ver) \(($build)\)" | str trim
    } else {
      $"($prod) ($ver)" | str trim
    }
    let cpu = (run-capture "sysctl" ["-n" "machdep.cpu.brand_string"] | default $arch)
    let cores = (
      run-capture "sysctl" ["-n" "hw.ncpu"]
      | default (sys cpu | length | into string)
      | into int
    )
    {
      os: $os_label
      cpu: $cpu
      cores: $cores
    }
  } else {
    let os_label = $"($nu.os-info.name) ($nu.os-info.kernel_version)"
    let cpu = (read-linux-cpu-model | default $arch)
    let cores = (sys cpu | length)
    {
      os: $os_label
      cpu: $cpu
      cores: $cores
    }
  }

  let commit = (run-capture "git" ["rev-parse" "--short" "HEAD"] $repo_root | default "unknown")
  let rustc = (run-capture "rustc" ["--version"] | default "unknown")

  {
    date: (date now | format date "%Y-%m-%d")
    commit: $commit
    os: $host.os
    arch: $arch
    cpu: $host.cpu
    cores: $host.cores
    rustc: $rustc
  }
}

# Measure ox binary size, startup latency, memory footprint, and optional Criterion hot-path
# benchmarks, printing structured JSON to stdout.
def main [
  --build # Rebuild target/release/ox before measuring.
  --runs (-n): int = 20 # Number of --version invocations for startup timing.
  --compare # Compare against installed claude, codex, and omp binaries on PATH.
  --criterion # Run ox-core and ox-tui Criterion benchmarks and summarize medians.
]: nothing -> nothing {
  if $runs < 1 {
    error make {msg: "--runs must be at least 1"}
  }

  let repo_root = ($SCRIPT_DIR | path dirname)
  let ox_bin = ($repo_root | path join "target/release/ox")

  if $build or not ($ox_bin | path exists) {
    run-cargo ["build" "--release" "-p" "ox"] $repo_root
  }

  mut targets = [(measure-cli "ox" $ox_bin $runs $OX_IDLE_ARGS)]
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
    environment: (collect-env-info $repo_root)
    runs: $runs
    targets: $targets
    criterion: $criterion
  }

  $report | to json --indent 2 | print
}
