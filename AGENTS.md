# AGENTS.md: oxide-code

`oxide-code` (`ox`) is a minimal Rust core AI coding agent harness with external extension protocols. This file adds repository-specific pointers on top of the shared instructions in `devkit` and `agents.nix`.

## Read Before You Edit

| When the change touches               | Read                                                   |
| ------------------------------------- | ------------------------------------------------------ |
| Workspace crates or plugin boundaries | [Architecture Overview](docs/architecture/overview.md) |
| Docs, issues, or pull requests        | [Conventions](docs/conventions.md)                     |
| Tests                                 | [Testing](docs/testing.md)                             |

## Verification

Run after implementation and before review:

```bash
nix develop -c run-hooks                          # Format, spelling, and Clippy across all targets
cargo build                                       # Build workspace
cargo clippy --all-targets -- -D warnings         # Lint all targets
cargo doc --no-deps                               # Check rustdoc lints
cargo test                                        # Run tests
cargo llvm-cov --workspace --show-missing-lines   # Check test coverage
cargo deny check                                  # Check dependencies when Cargo.toml or Cargo.lock changes
```
