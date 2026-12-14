# Releasing

## Versioning

Maurice uses semantic versioning in the form `0.MINOR.PATCH` until a release has proven
stable in production; `1.0.0` is reserved for that.

- A merge to `main` that **adds a feature** bumps MINOR (`0.3.0` → `0.4.0`).
- A merge that has **only fixes, clean-ups or docs** bumps PATCH (`0.4.0` → `0.4.1`).
- The bump, a `CHANGELOG.md` entry and a `vX.Y.Z` tag are part of **every** merge to `main`.
- Every `0.x` release is published as a GitHub **pre-release**.

Release history before the first binary release was tagged retroactively: `v0.1.0` (Alpha),
`v0.2.0` (MVP wave 1). `v0.3.0` is the first release with binaries.

## Where the version lives

One place: `version` under `[workspace.package]` in the root `Cargo.toml`. Every crate
inherits it (`version.workspace = true`). `scripts/version.sh` copies it into the private pnpm
packages (`packages/web`, `packages/ui`) and `Cargo.lock`, and checks that nothing drifted:

```
scripts/version.sh                 # print the version
scripts/version.sh set 0.4.0       # bump Cargo.toml, both package.json files, Cargo.lock
scripts/version.sh check v0.4.0    # what CI and the release workflow run
```

`maurice --version` prints the Cargo version. The panel UI and API do not show a version yet.

## Cutting a release

On the feature branch, before merging:

1. `scripts/version.sh set X.Y.Z` (MINOR for a feature, PATCH for fixes only).
2. In `CHANGELOG.md`, move the `[Unreleased]` items into a new `## [X.Y.Z] - YYYY-MM-DD`
   section (Added / Changed / Fixed, written for an operator; say what was checked on a real
   host and what is covered by tests only) and update the compare links at the bottom.
3. Commit: `Release X.Y.Z` with the highlights as bullets.

Then:

```
git switch main
git merge --no-ff <branch>
cargo build --workspace && cargo test --workspace    # sanity on the merge result
git tag -a vX.Y.Z -m "Maurice X.Y.Z"
git push origin main
git push origin vX.Y.Z
```

Push the tag to `origin` by name. Never `git push --tags` and never push tags to any other
remote.

The tag starts `.github/workflows/release.yml`:

1. **check**: the tag equals `v` + the Cargo version (and the package.json files and
   `Cargo.lock` agree); `CHANGELOG.md` has a section for it.
2. **build** (x86_64 on `ubuntu-24.04`, aarch64 on `ubuntu-24.04-arm`): `pnpm build` for the
   embedded UI, then `scripts/package-release.sh build`, which compiles a static musl binary,
   checks `maurice --version` and writes `maurice-X.Y.Z-linux-<arch>.tar.gz`.
3. **publish**: adds `install.sh`, writes `SHA256SUMS`, creates the GitHub release from the
   tag with the changelog section as notes, as a pre-release for `0.x`.

If the workflow fails before **publish**, fix the problem on `main`, then move the tag:
`git tag -d vX.Y.Z && git push origin :refs/tags/vX.Y.Z`, tag again and push. Once a release is
published, do not move its tag; release a PATCH instead.

## Building a release locally

The workflow runs the same script, so a local build is a faithful dry run:

```
sudo apt install musl-tools                      # musl-gcc: ring and zstd are compiled from C
rustup target add x86_64-unknown-linux-musl
pnpm install && pnpm build                       # the binary embeds packages/web/dist
scripts/package-release.sh build                 # dist/maurice-<version>-linux-x86_64.tar.gz
cp install.sh dist/ && scripts/package-release.sh checksums
sudo sh dist/install.sh --tarball dist/maurice-<version>-linux-x86_64.tar.gz   # offline install
scripts/package-release.sh notes                 # the release notes the workflow will use
```

The script refuses to package when `packages/web/dist/index.html` is missing, so a binary
without its UI cannot be released by accident.

## Why static musl binaries

The panel links no system C library besides libc: TLS is rustls (`ring`), PostgreSQL is pure
Rust (`sqlx`), compression is a vendored `zstd`. The musl build is fully static
(`static-pie linked`), so one tarball runs on any Linux distribution with systemd and
Podman 5, with no glibc floor. User lookups go through commands (`useradd`, `id`, `getent`)
rather than NSS in the process, so musl's lack of NSS modules does not matter.

## Retroactive tags

Tag once, from any clone with the full history. The tag dates are set to the merge dates.

| Tag | Commit | Date | What |
|---|---|---|---|
| `v0.1.0` | `f1a23f4` Merge the Alpha showcase | 2026-10-23 | Alpha |
| `v0.2.0` | `ed9774e` Merge build arguments for built services | 2026-11-03 | MVP wave 1 |

```
GIT_COMMITTER_DATE="2026-10-23T20:26:54+09:00" git tag -a v0.1.0 f1a23f4000ad562a348d26f32eebab4b64db52e3 -m "Maurice 0.1.0 (Alpha)"
GIT_COMMITTER_DATE="2026-11-03T18:49:39+09:00" git tag -a v0.2.0 ed9774e1353b7e8bab0490782c75a5f54fe16555 -m "Maurice 0.2.0 (MVP wave 1)"
git push origin v0.1.0 v0.2.0
```

Those commits have no workflow files, so pushing their tags starts no release run; they get
no binaries. Optionally create notes-only pre-releases for them:

```
gh release create v0.1.0 --verify-tag --prerelease --title "Maurice 0.1.0 (Alpha)" --notes-file <(scripts/package-release.sh notes 0.1.0)
gh release create v0.2.0 --verify-tag --prerelease --title "Maurice 0.2.0 (MVP wave 1)" --notes-file <(scripts/package-release.sh notes 0.2.0)
```

`install.sh` without `--version` installs the highest `X.Y.Z` among published releases, so
the order in which these are created does not matter. A release without assets for the
machine's architecture fails with a clear download error.
