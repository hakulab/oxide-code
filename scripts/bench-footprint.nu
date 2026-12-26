#!/usr/bin/env nu

# Measure ox binary size, startup latency, memory footprint, and optional Criterion benchmarks.

use std-rfc/str

const SCRIPT_DIR = path self "."
const BYTES_PER_MIB = 1048576.0
const KIB_PER_MIB = 1024.0
const COMPARE_TARGETS = ["claude" "codex" "omp"]

def cargo-target-dir [repo_root: path]: nothing -> path {
  let meta = (
    try {
      do {
        cd $repo_root
        (
          ^cargo metadata
            --no-deps
            --format-version 1
          | complete
        )
      }
    } catch {
      null
    }
  )
  if $meta != null and $meta.exit_code == 0 {
    let parsed = (try { $meta.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with "record") {
      let dir = ($parsed | get --optional target_directory | default "")
      if ($dir | is-not-empty) {
        return $dir
      }
    }
  }

  $repo_root | path join ($env.CARGO_TARGET_DIR? | default --empty "target")
}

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
      let result = (^$binary --version | complete)
      let elapsed = (((date now) - $start) / 1ms)
      if $result.exit_code != 0 {
        error make {msg: $"($binary) --version failed with exit code ($result.exit_code)"}
      }
      $elapsed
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
  let pattern = if $is_macos {
    '(?m)^\s*(?<val>\d+)\s+maximum resident set size\b'
  } else {
    '(?m)Maximum resident set size \(kbytes\):\s*(?<val>\d+)'
  }
  let divisor = if $is_macos { $BYTES_PER_MIB } else { $KIB_PER_MIB }

  let parsed = ($stderr | parse --regex $pattern)
  if ($parsed | is-empty) {
    return null
  }
  (($parsed | first | get val | into float) / $divisor)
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
      if $result.exit_code != 0 {
        error make {msg: $"/usr/bin/time ($time_flag) ($binary) --version failed with exit code ($result.exit_code)"}
      }
      parse-peak-rss-mib $result.stderr $is_macos
    }
    | where { $in != null }
  )

  if ($values | is-empty) {
    return null
  }

  $values | math median | math round --precision 2
}

# Launch `binary` in a PTY via `script`, sample RSS after `wait_sec` seconds, and clean up.
def measure-pty-idle-rss [
  binary: path
  args: list<string>
  wait_sec: int = 2
]: nothing -> oneof<float, nothing> {
  let probe = ($SCRIPT_DIR | path join "lib/measure-pty-idle-rss.sh")
  let result = (
    ^$probe ($wait_sec | into string) $binary ...$args
    | complete
  )
  if $result.exit_code != 0 {
    if ($result.stderr | is-not-empty) {
      print --stderr --no-newline $result.stderr
    }
    error make {msg: $"($probe) failed with exit code ($result.exit_code)"}
  }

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
  | get --optional 0
  | default "unknown"
}

def binary-size-mib [binary: path]: nothing -> float {
  let bytes = (ls --all $binary | get 0.size | into int)
  ($bytes / $BYTES_PER_MIB) | math round --precision 2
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

def is-generic-runtime [target: path]: nothing -> bool {
  let name = ($target | path basename)
  (
    $name in ["node" "bun" "deno" "sh" "bash" "dash" "zsh" "env"]
    or ($name | str starts-with "python")
  )
}

# Split a shell command line into raw and unquoted tokens, returning null on unclosed quotes or
# unquoted shell control operators.
def split-shell-words [
  line: string
]: nothing -> oneof<list<record<raw: string, value: string>>, nothing> {
  mut tokens: list<record<raw: string, value: string>> = []
  mut raw = ""
  mut value = ""
  mut in_token = false
  mut quote = ""
  mut escaped = false

  for ch in ($line | split chars) {
    if $escaped {
      $raw = $"($raw)($ch)"
      $value = $"($value)($ch)"
      $in_token = true
      $escaped = false
      continue
    }

    if $quote == "'" {
      $raw = $"($raw)($ch)"
      if $ch == "'" {
        $quote = ""
      } else {
        $value = $"($value)($ch)"
      }
      continue
    }

    if $quote == '"' {
      $raw = $"($raw)($ch)"
      if $ch == "\\" {
        $escaped = true
      } else if $ch == '"' {
        $quote = ""
      } else {
        $value = $"($value)($ch)"
      }
      continue
    }

    if $ch in [" " "\t"] {
      if $in_token {
        $tokens = (
          $tokens
          | append {
            raw: $raw
            value: $value
          }
        )
        $raw = ""
        $value = ""
        $in_token = false
      }
      continue
    }

    if $ch in [";" "|" "&" "<" ">" "`" "(" ")"] {
      return null
    }

    if $ch == "\\" {
      $raw = $"($raw)($ch)"
      $in_token = true
      $escaped = true
      continue
    }

    if $ch in ["'" '"'] {
      $raw = $"($raw)($ch)"
      $in_token = true
      $quote = $ch
      continue
    }

    $raw = $"($raw)($ch)"
    $value = $"($value)($ch)"
    $in_token = true
  }

  if $escaped or ($quote | is-not-empty) {
    return null
  }
  if $in_token {
    $tokens = (
      $tokens
      | append {
        raw: $raw
        value: $value
      }
    )
  }
  $tokens
}

# Extract the target binary from a pass-through `exec` wrapper line with optional flag arguments
# before `"$@"`, returning null for non-exec lines, positional arguments, or shell operators.
export def parse-exec-target [line: string]: nothing -> oneof<string, nothing> {
  let tokens = (split-shell-words $line)
  if $tokens == null or ($tokens | is-empty) {
    return null
  }
  if ($tokens | first | get value) != "exec" {
    return null
  }

  let count = ($tokens | length)
  mut idx = 1

  while $idx < $count {
    let tok = ($tokens | get $idx | get value)
    if $tok == "--" {
      $idx += 1
      break
    } else if $tok == "-a" {
      $idx += 2
    } else if $tok in ["-c" "-l"] {
      $idx += 1
    } else {
      break
    }
  }

  if $idx >= $count {
    return null
  }

  let target = ($tokens | get $idx | get value)
  if ($target | is-empty) {
    return null
  }
  $idx += 1

  mut end = $count
  if $end > $idx {
    let last_raw = ($tokens | get ($end - 1) | get raw)
    if $last_raw in ['"$@"' '$@' '"$*"' '$*'] {
      $end -= 1
    }
  }

  while $idx < $end {
    let opt = ($tokens | get $idx | get value)
    if $opt == "--" {
      $idx += 1
      if $idx < $end {
        return null
      }
      break
    }
    if not ($opt | str starts-with "-") or $opt == "-" {
      return null
    }
    $idx += 1

    if $idx < $end and not ($opt | str contains "=") {
      let next_val = ($tokens | get $idx | get value)
      if not ($next_val | str starts-with "-") {
        $idx += 1
      }
    }
  }

  $target
}

# Resolve a binary on PATH, following symlinks and up to 6 shell wrapper scripts.
def resolve-binary [cmd: string]: nothing -> oneof<path, nothing> {
  let found = (which $cmd | where type == "external" | get --optional 0.path)
  if $found == null {
    return null
  }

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
      let candidate = (parse-exec-target $line)
      if $candidate != null {
        $target_str = $candidate
      }
    }

    if $target_str == null or not ($target_str | path exists) {
      break
    }

    let resolved = ($target_str | path expand)
    if (is-generic-runtime $target_str) or (is-generic-runtime $resolved) {
      break
    }
    if $resolved == $current {
      break
    }
    $current = $resolved
  }

  $current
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

def run-criterion-benches [
  repo_root: path
  target_dir: path
]: nothing -> list<record> {
  let started_at = ((date now) - 1sec)
  run-cargo ["bench" "-p" "ox-core" "--bench" "hot_paths"] $repo_root
  run-cargo ["bench" "-p" "ox-tui" "--bench" "render"] $repo_root

  let pattern = ($target_dir | path join "criterion/ox_*/*/new/estimates.json")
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
    | get --optional 0
  )
  if $line == null {
    return null
  }

  let value = (
    $line
    | split row --number 2 ":"
    | get --optional 1
    | default ""
    | str trim
  )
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
  --build # Rebuild the release ox binary before measuring.
  --runs (-n): int = 20 # Number of --version invocations for startup timing.
  --compare # Compare against installed claude, codex, and omp binaries on PATH.
  --criterion # Run ox-core and ox-tui Criterion benchmarks and summarize medians.
]: nothing -> nothing {
  if $runs < 1 {
    error make {msg: "--runs must be at least 1"}
  }

  let repo_root = ($SCRIPT_DIR | path dirname)
  let target_dir = (cargo-target-dir $repo_root)
  let ox_bin = ($target_dir | path join "release/ox")

  if $build or not ($ox_bin | path exists) {
    run-cargo ["build" "--release" "-p" "ox"] $repo_root
  }

  let bench_dir = (mktemp --directory --tmpdir "ox-bench-XXXXXX")
  mut targets = try {
    let idle_config = ($bench_dir | path join "config.toml")
    (
      '
      default_model = "bench"

      [providers.anthropic]
      wire = "anthropic"
      api_key = "bench-dummy"

      [models.bench]
      provider = "anthropic"
      model = "claude-sonnet-5-5"
      '
      | str dedent
    )
    | save --force $idle_config
    let ox_idle_args = ["--config" $idle_config "--no-session" "--trust"]
    let xdg_runtime = ($bench_dir | path join "xdg/runtime")
    mkdir $xdg_runtime
    ^chmod 700 $xdg_runtime
    let xdg_env = {
      XDG_CONFIG_HOME: ($bench_dir | path join "xdg/config")
      XDG_DATA_HOME: ($bench_dir | path join "xdg/data")
      XDG_DATA_DIRS: ($bench_dir | path join "xdg/data-dirs")
      XDG_STATE_HOME: ($bench_dir | path join "xdg/state")
      XDG_CACHE_HOME: ($bench_dir | path join "xdg/cache")
      XDG_RUNTIME_DIR: $xdg_runtime
    }
    # --trust trusts cwd, so run from an empty temp dir with isolated XDG dirs to skip host
    # config and MCP servers.
    do {
      cd $bench_dir
      with-env $xdg_env {
        [(measure-cli "ox" $ox_bin $runs $ox_idle_args)]
      }
    }
  } finally {
    rm --recursive --force $bench_dir
  }

  if $compare {
    for name in $COMPARE_TARGETS {
      let resolved = (resolve-binary $name)
      if $resolved != null {
        $targets = ($targets | append (measure-cli $name $resolved $runs null))
      }
    }
  }

  let criterion = if $criterion {
    run-criterion-benches $repo_root $target_dir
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
