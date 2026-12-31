#!/usr/bin/env nu

# Unit tests for `parse-exec-target` in `scripts/bench-footprint.nu`.

use std/assert
use ./bench-footprint.nu [parse-exec-target]

# Run unit tests for `parse-exec-target`.
def main []: nothing -> nothing {
  let cases = [
    {
      name: "bare target with $@"
      line: 'exec /usr/bin/ox "$@"'
      expected: "/usr/bin/ox"
    }
    {
      name: "double-quoted target with spaces"
      line: '  exec "/opt/my tool/bin/ox" "$@"'
      expected: "/opt/my tool/bin/ox"
    }
    {
      name: "single-quoted target"
      line: "exec '/nix/store/abc/bin/ox' \"$@\""
      expected: "/nix/store/abc/bin/ox"
    }
    {
      name: "makeWrapper --add-flag quoted options"
      line: "exec '/nix/store/omp/bin/omp' '--config' '/nix/store/a.yml' \"$@\""
      expected: "/nix/store/omp/bin/omp"
    }
    {
      name: "multiple flag value pairs"
      line: 'exec "/nix/store/omp/bin/omp"  --config /nix/store/a.yml --config /nix/store/b.yml "$@" '
      expected: "/nix/store/omp/bin/omp"
    }
    {
      name: 'composite --flag="val" token'
      line: 'exec /usr/bin/omp --config="/path/with spaces/a.yml" "$@"'
      expected: "/usr/bin/omp"
    }
    {
      name: "flag with $VAR value"
      line: 'exec /usr/bin/omp --config "$HOME/.omp.yml" "$@"'
      expected: "/usr/bin/omp"
    }
    {
      name: "boolean flag before value flag"
      line: 'exec /usr/bin/omp --verbose --config /a.yml "$@"'
      expected: "/usr/bin/omp"
    }
    {
      name: "exec -a argv0"
      line: 'exec -a "$0" "/nix/store/claude/bin/.claude-wrapped" "$@"'
      expected: "/nix/store/claude/bin/.claude-wrapped"
    }
    {
      name: "exec -- separator"
      line: 'exec -- /usr/bin/ox "$@"'
      expected: "/usr/bin/ox"
    }
    {
      name: "exec -c clean environment"
      line: 'exec -c /usr/bin/ox "$@"'
      expected: "/usr/bin/ox"
    }
    {
      name: "exec -l login dash"
      line: 'exec -l /usr/bin/ox "$@"'
      expected: "/usr/bin/ox"
    }
    {
      name: "combined exec options"
      line: 'exec -c -l -a "$0" -- /usr/bin/ox --flag "$@"'
      expected: "/usr/bin/ox"
    }
    {
      name: "trailing -- before $@"
      line: 'exec /usr/bin/ox -- "$@"'
      expected: "/usr/bin/ox"
    }
    {
      name: "bare $@ forwarding"
      line: 'exec /usr/bin/ox $@'
      expected: "/usr/bin/ox"
    }
    {
      name: "quoted $* forwarding"
      line: 'exec /usr/bin/ox "$*"'
      expected: "/usr/bin/ox"
    }
    {
      name: "no forwarding args"
      line: 'exec /usr/bin/ox --version'
      expected: "/usr/bin/ox"
    }
    {
      name: "reject positional script argument"
      line: 'exec /usr/bin/node /app/cli.js "$@"'
      expected: null
    }
    {
      name: "reject positional after --flag=val"
      line: 'exec /usr/bin/omp --config=/a.yml /app/cli.js "$@"'
      expected: null
    }
    {
      name: "reject positional after --flag val"
      line: 'exec /usr/bin/omp --config /a.yml /app/cli.js "$@"'
      expected: null
    }
    {
      name: "reject positional after --"
      line: 'exec /usr/bin/ox -- /app/cli.js "$@"'
      expected: null
    }
    {
      name: "reject semicolon shell metacharacter"
      line: 'exec /usr/bin/ox "$@"; echo done'
      expected: null
    }
    {
      name: "reject pipe shell metacharacter"
      line: 'exec /usr/bin/ox "$@" | cat'
      expected: null
    }
    {
      name: "reject ampersand shell metacharacter"
      line: 'exec /usr/bin/ox "$@" && true'
      expected: null
    }
    {
      name: "reject unclosed double quote"
      line: 'exec "/usr/bin/ox "$@"'
      expected: null
    }
    {
      name: "reject unclosed single quote"
      line: "exec '/usr/bin/ox"
      expected: null
    }
    {
      name: "reject non-exec line"
      line: 'export PATH="/usr/bin:$PATH"'
      expected: null
    }
    {
      name: "reject exec without target"
      line: 'exec -a "$0"'
      expected: null
    }
  ]

  for case in $cases {
    let actual = (parse-exec-target $case.line)
    assert equal $actual $case.expected $"case failed: ($case.name)"
  }
}
