# Releasing

Follow devkit's [release guide] for the shared tag and publication rules. This page records the workspace layout, changelog drafting, tag publishing, and release gates specific to `oxide-code`.

## Workspace and Release Assets

All workspace crates inherit `[workspace.package].version` from the root `Cargo.toml`. Each release archive (`oxide-code-<target>.tar.gz`) bundles `ox` and all official `plugins/ox-plugin-*` binaries (see [Official Plugins]) alongside `LICENSE`, `THIRD-PARTY-NOTICES`, and the bundled `packages/` directory.

The release workflow builds `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin`, attaches a `.sha256` sidecar per archive, and signs each archive with a GitHub build provenance attestation.

## Prepare a Release

1. Update `[workspace.package].version` in `Cargo.toml`, update `version` (and `min_ox_version` when needed) in `packages/default/package.toml`, and refresh `Cargo.lock`:

   ```bash
   cargo update --workspace
   ```

2. Draft the `CHANGELOG.md` entry from merged pull requests with devkit's changelog generator:

   ```bash
   nix run github:hakulab/devkit/v12#changelog -- vX.Y.Z
   ```

3. Confirm that the [Release workflow] passes on the release preparation PR. It checks that the workspace and bundled package versions match and builds the archives.

4. Merge the PR into `main` and wait for `.github/workflows/ci.yml` to pass on that commit.

## Publish a Tag

Push an annotated or lightweight tag matching `v<version>` on the verified `main` commit (tags containing `-` publish as prereleases):

```bash
git tag vX.Y.Z
git push origin vX.Y.Z
```

On a tag push, the [Release workflow] builds the archives and checks the tag in parallel. The version after the leading `v` must match both the workspace version in `Cargo.toml` and the package version in `packages/default/package.toml`. Once the versions match and `ci.yml` passes on the tagged commit, the workflow builds and pins `packages.default` in the `cache.hakula.xyz` Nix binary cache for `x86_64-linux` and `aarch64-darwin`.

After all archive builds and cache pins succeed, the workflow attests each archive and publishes the GitHub Release with notes from `CHANGELOG.md`. It then dispatches `update.yml` on `hakulab/homebrew-tap` for the `oxide-code` formula.

To verify a tag manually, run the [Release workflow] on the tag with `notes` empty and `publish` unchecked. The run stops after the archive builds and tag checks. Check `publish` to also pin the Nix packages, publish the release, and notify the Homebrew tap.

## Verify and Recover

After the workflow finishes, verify the release:

- Check that the release includes an archive and its `.sha256` sidecar for every target.
- Run `gh attestation verify <archive> --repo hakulab/oxide-code` on one archive.
- Confirm `nix run github:hakulab/oxide-code/vX.Y.Z -- --version` prints the released version.
- Review the formula update PR on `hakulab/homebrew-tap`.

If recovery or note updates are needed:

- **Republish release notes**: update `CHANGELOG.md` on `main` and run the [Release workflow] from `main` with `notes` set to the tag (`vX.Y.Z`). This skips builds and ignores `publish`.
- **Recover a failed tag run**: if `tagged-ci` failed because CI had not passed on the tagged commit, rerun `ci.yml` on that commit and then rerun the failed release jobs. Any source change requires a new version tag.

[Official Plugins]: docs/reference/plugins/index.md
[release guide]: https://github.com/hakulab/devkit/blob/v12/docs/releasing.md
[Release workflow]: https://github.com/hakulab/oxide-code/actions/workflows/release.yml
