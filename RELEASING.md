# Releasing

Follow devkit's [release guide](https://github.com/hakulab/devkit/blob/v6/docs/releasing.md) for the shared tag and publication rules. This page records the workspace layout, changelog drafting, tag publishing, and release gates specific to `oxide-code`.

## Workspace and Release Assets

All workspace crates inherit `[workspace.package].version` from the root `Cargo.toml`. Each release archive (`oxide-code-<target>.tar.gz`) bundles five binaries alongside `LICENSE` and `THIRD-PARTY-NOTICES`:

- `ox` (`crates/ox`)
- `ox-plugin-compaction` (`plugins/ox-plugin-compaction`)
- `ox-plugin-mcp` (`plugins/ox-plugin-mcp`)
- `ox-plugin-stats` (`plugins/ox-plugin-stats`)
- `ox-plugin-statusline` (`plugins/ox-plugin-statusline`)

The release workflow builds `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin`, attaches a `.sha256` sidecar per archive, and signs each archive with a GitHub build provenance attestation.

## Prepare a Release

1. Update `[workspace.package].version` in `Cargo.toml` and refresh `Cargo.lock`:

   ```bash
   cargo update --workspace
   ```

2. Draft the `CHANGELOG.md` entry from merged pull requests with devkit's changelog generator:

   ```bash
   nix run github:hakulab/devkit/v6#changelog -- vX.Y.Z
   ```

3. Merge the release preparation PR into `main` and wait for `.github/workflows/ci.yml` to pass on that commit.

## Publish a Tag

Push an annotated or lightweight tag matching `v<version>` on the verified `main` commit (tags containing `-` publish as prereleases):

```bash
git tag vX.Y.Z
git push origin vX.Y.Z
```

The [Release workflow](.github/workflows/release.yml) runs these stages in order:

1. **Tagged CI gate**: waits for a successful `ci.yml` run on the tagged commit via `hakulab/devkit/.github/actions/tagged-ci@v6`.
2. **Release builds**: compiles all five binaries for every target, generates `THIRD-PARTY-NOTICES` with `cargo-about` using `about.toml` and `licenses/about.hbs`, and packages the `.tar.gz` archives and `.sha256` sidecars.
3. **Nix cache pin**: runs `hakulab/devkit/.github/workflows/nix-cache.yml@v6` to build and pin `packages.default` in the `hakula` Cachix cache on `x86_64-linux` and `aarch64-darwin`.
4. **GitHub Release**: attests every archive with `actions/attest@v4` and publishes the release and notes from `CHANGELOG.md` via `hakulab/devkit/.github/actions/publish-release@v6`.
5. **Homebrew tap**: dispatches `update.yml` on `hakulab/homebrew-tap` for the `oxide-code` formula via `hakulab/devkit/.github/workflows/homebrew.yml@v6`.

## Verify and Recover

After the workflow finishes, verify the release:

- Check that all four release assets (two archives and two `.sha256` sidecars) are attached.
- Run `gh attestation verify <archive> --repo hakulab/oxide-code` on one archive.
- Confirm `nix run github:hakulab/oxide-code/vX.Y.Z -- --version` prints the released version.
- Review the formula update PR on `hakulab/homebrew-tap`.

If recovery or note updates are needed:

- **Republish release notes**: update `CHANGELOG.md` on `main` and dispatch `.github/workflows/release.yml` with the `notes` input set to the tag (`vX.Y.Z`).
- **Recover a failed tag run**: if `tagged-ci` failed because CI had not passed on the tagged commit, rerun `ci.yml` on that commit and then rerun the failed release jobs. Any source change requires a new version tag.
