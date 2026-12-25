# Shared Nix tool-resolution and temporary directory helpers for repository scripts.

# Build pinned Nix packages against `repo_root`'s `flake.lock` and prepend their `bin`
# directories to `$env.PATH`.
export def resolve-nix-path [
  repo_root: path
  tools: table<cmd: string, pkg: string>
]: nothing -> list<string> {
  let pkgs = ($tools | get pkg | uniq)
  if ($pkgs | is-empty) {
    return $env.PATH
  }

  let tool_bins = (
    ^nix build ...$pkgs
      --inputs-from $repo_root
      --no-link
      --print-out-paths
    | lines
    | each { $in | path join "bin" }
  )
  $tool_bins | append $env.PATH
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

# Create a unique temporary directory in the system temporary directory with an `ox-` prefix.
export def make-ox-tmpdir [prefix: string]: nothing -> path {
  mktemp --directory --tmpdir $"ox-($prefix).XXXXXX"
}
