# Shared Nix tool-resolution and temporary directory helpers for repository scripts.

# Resolve required external commands, building any missing pinned Nix packages and prepending
# their `bin` directories to `$env.PATH`.
export def resolve-nix-path [
  repo_root: path
  tools: table<cmd: string, pkg: string>
]: nothing -> list<string> {
  let missing_pkgs = (
    $tools
    | where { (which $in.cmd | is-empty) }
    | get pkg
    | uniq
  )

  if ($missing_pkgs | is-empty) {
    $env.PATH
  } else {
    let tool_bins = (
      ^nix build ...$missing_pkgs
        --inputs-from $repo_root
        --no-link
        --print-out-paths
      | lines
      | each { $in | path join "bin" }
    )
    $tool_bins | append $env.PATH
  }
}

# Build a single pinned Nix package against `repo_root`'s `flake.lock` and return its store path.
export def nix-out-path [
  repo_root: path
  pkg: string
]: nothing -> path {
  (
    ^nix build $pkg
      --inputs-from $repo_root
      --no-link
      --print-out-paths
    | str trim
  )
}

# Create a unique temporary directory under `$TMPDIR/ox`.
export def make-ox-tmpdir [prefix: string]: nothing -> path {
  let ox_tmp = ($env.TMPDIR? | default --empty "/tmp" | path join "ox")
  mkdir $ox_tmp
  mktemp --directory --tmpdir-path $ox_tmp $"($prefix).XXXXXX"
}
