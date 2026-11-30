# AGENTS.md: oxide-code

`oxide-code` (`ox`) is a minimal Rust core AI coding agent harness with external extension protocols. This file adds repository-specific pointers on top of the shared instructions in `devkit` and `agents.nix`.

## Documentation

| Document                                                       | Purpose                                                  |
| -------------------------------------------------------------- | -------------------------------------------------------- |
| [docs/README.md](docs/README.md)                               | Documentation index and maintenance rules                |
| [docs/architecture/overview.md](docs/architecture/overview.md) | Workspace layout and crate dependency boundaries         |
| [docs/conventions.md](docs/conventions.md)                     | Repository-specific testing, RFC, and verification rules |

## Verification

Run after implementation and before review:

```bash
nix develop -c run-hooks                    # Format, spelling, and Clippy across all targets
cargo build                                 # Build workspace
cargo clippy --all-targets -- -D warnings   # Lint all targets
cargo doc --no-deps                         # Check rustdoc lints
cargo test                                  # Run tests
cargo deny check                            # Check dependencies when Cargo.toml or Cargo.lock changes
```
