# Conventions

Shared rules live upstream so they stay consistent across repositories:

| Area                                          | Source                                                      |
| --------------------------------------------- | ----------------------------------------------------------- |
| CI, GitHub, Nix, and releases                 | [hakulab/devkit](https://github.com/hakulab/devkit)         |
| Writing, code design, testing, and delegation | [hakulab/agents.nix](https://github.com/hakulab/agents.nix) |
| Rust, spelling, and Git workflow skills       | [hakulab/plugins](https://github.com/hakulab/plugins)       |

This page records only the rules specific to `oxide-code`.

## Architecture and Boundaries

- **Minimal core**: Keep `ox-core` small and free of terminal UI dependencies. Follow the one-way dependency graph in [Architecture Overview](architecture/overview.md#dependency-boundaries).
- **Out-of-process extensions**: Official plugins under `plugins/` are standalone executables with no Rust crate dependency on `ox-core` internals.

## Testing

- Mock HTTP wire traffic with `wiremock` and isolate filesystem state with `tempfile`.
- Exercise command hooks and stdio JSON-RPC plugins over real child processes or pipe harnesses so framing, timeouts, and exit codes are verified.

## Documentation and RFCs

- **Shipped behavior only**: Record only behavior, flags, schemas, and protocols that exist in the codebase. Add `docs/reference/` pages and additional `docs/architecture/` pages in the PR that ships the feature, and update affected docs in the same PR as behavior changes.
- **Focused pages**: Keep each document under ~300 lines. When a topic outgrows its page, split it into a focused sibling page under `architecture/` or `reference/`.
- **RFCs in GitHub Issues**: Track design proposals and surveys as GitHub issues (`rfc`, `design` labels).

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
