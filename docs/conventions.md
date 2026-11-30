# Conventions

Shared Rust, design, writing, Git, and review rules live in `devkit`, `agents.nix`, and the `rust` / `cspell` / `git-workflow` skills. This page records only the rules specific to `oxide-code`.

## Architecture and Boundaries

- **Minimal core**: Keep `ox-core` small and free of terminal UI dependencies. Follow the one-way dependency graph in [Architecture Overview](architecture/overview.md#dependency-boundaries).
- **Out-of-process extensions**: Official plugins under `plugins/` are standalone executables communicating over the protocols in [Plugins](architecture/plugins.md), with no Rust crate dependency on `ox-core` internals.

## Testing

- Mock HTTP wire traffic with `wiremock` and isolate filesystem state with `tempfile`.
- Exercise command hooks and stdio JSON-RPC plugins over real child processes or pipe harnesses so framing, timeouts, and exit codes are verified.

## Documentation and RFCs

- Track design proposals and surveys as GitHub RFC issues (`rfc`, `design` labels), never as static docs under `docs/design/` or `docs/research/`.
- Follow the directory layout and anti-bloat rules in [docs/README.md](README.md), and update affected living docs in the same PR as schema, CLI, or protocol changes.

## Verification

Run before review:

```bash
nix develop -c run-hooks                    # Format, spelling, and Clippy across all targets
cargo build                                 # Build workspace
cargo clippy --all-targets -- -D warnings   # Lint all targets
cargo doc --no-deps                         # Check rustdoc lints
cargo test                                  # Run tests
cargo deny check                            # Check dependencies when Cargo.toml or Cargo.lock changes
```
