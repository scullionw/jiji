# Releasing Jiji for macOS

Jiji ships outside the Mac App Store through GitHub Releases. Pushing an `app-v*` tag starts `.github/workflows/release-macos.yml`, which builds `Jiji.app` for Apple Silicon, signs and notarizes it, and drafts a release with:

| Asset | |
|---|---|
| `Jiji_darwin_aarch64.dmg` | The download. `https://github.com/scullionw/jiji/releases/latest/download/Jiji_darwin_aarch64.dmg` always serves the newest; the README and the website link to it. |
| `Jiji_darwin_aarch64.app.tar.gz` and `.sig` | What an installed copy downloads to update itself, and its signature. |
| `jiji-ssh-*` | [SSH helpers](docs/ssh.md) for stable releases. Verify all four assets in the draft. Their SHA-256 values are compiled into the signed client. |
| `latest.json` | The updater's manifest: the version, the notes, and where the archive is. It has one entry, `darwin-aarch64`. |

Jiji ships for Apple Silicon only, which keeps the download small. If another architecture is ever added, it is a separate build with its own DMG, archive and manifest entry (`JIJI_TARGET` in `scripts/bundle.sh`), never a second half of a universal binary. An Intel install finds no entry for itself in the manifest and stays on 0.5.0, the last universal release.

The app binary is `jiji-desktop`, and it embeds the `jiji` command line from `crates/jiji-cli`: the `jiji` entry point the app installs forwards to it, so the DMG carries the CLI without a second executable.

Helper builds use native [GitHub-hosted runners](https://docs.github.com/en/actions/reference/runners/github-hosted-runners).
Linux x86-64, Linux ARM64 and Windows x64 jobs have read-only permissions.
The Mac job signs and notarizes the Apple Silicon helper. Keep the exact
uploaded bytes for the lifetime of that release. A replacement helper needs
a new build of the signed client. Alphas and development builds support
helpers installed from a trusted file or the host's PATH.

## Release flow

1. Set the version in `Cargo.toml` (`[workspace.package]`); every crate inherits it.
2. Give the version its own `## <version> - <date>` section in `CHANGELOG.md`. The workflow publishes that section as the release notes (and the notes the updater shows), and fails a tag that has none.
3. Verify, commit, tag and push:

```bash
cargo test --workspace
scripts/release-preflight app-v0.5.0
open target/release/bundle/Jiji.app

git commit -am "release 0.5.0"
git tag app-v0.5.0
git push origin HEAD app-v0.5.0
```

The workflow refuses a tag that does not match the workspace version.

4. The workflow leaves the release as a draft, so nothing reaches installed copies or the download link yet. Open the build it made, then publish:

```bash
gh release download app-v0.5.0 --pattern '*.dmg' --dir /tmp/jiji-0.5.0
open /tmp/jiji-0.5.0/Jiji_darwin_aarch64.dmg

gh release edit app-v0.5.0 --draft=false --latest
```

Publishing is the moment every install is offered the update. A draft that turns out wrong costs nothing: delete it (`gh release delete app-v0.5.0 --cleanup-tag`), fix, and tag again.

5. After publishing, bump the [cask](https://docs.brew.sh/Cask-Cookbook)
in a separate commit on the default branch. Reuse the DMG you just opened.
The script checks its bytes against the stable GitHub release and refuses
drafts, alphas and mismatched versions.

```bash
gh api repos/scullionw/jiji/releases/tags/app-v0.5.0 | python3 scripts/update-cask.py /tmp/jiji-0.5.0/Jiji_darwin_aarch64.dmg
ruby -c Casks/jiji.rb
```

## Preflight

`scripts/release-preflight [tag]` checks a release before its tag is pushed, so a mistake the workflow would only find after the push (or not at all) shows up here first. With no tag it checks `app-v<workspace version>`. It reports each check as ok, a warning or a blocker, and exits non-zero on any blocker:

- the tag matches the workspace version, and does not already tag another commit (a version that has shipped);
- `CHANGELOG.md` has a section for the version, with notes in it;
- the update feed in `crates/jiji-desktop/src/host/update.rs` is the latest release of the repository `origin` points at;
- the bundle builds for Apple Silicon, as the workflow builds it, into `target/release/bundle/Jiji.app`;
- its `Info.plist` passes `plutil -lint` and names the version, the binary is Apple Silicon only and built for the macOS floor the bundle declares, and `codesign --verify --deep --strict` passes;
- with `gh` signed in: every secret the workflow names is set (names only; an unset `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` is a warning, since an updater key may have no password), and the repository is public, which downloads and update checks need. Without `gh`, or signed out of it, these are skipped with a note.

It publishes, tags and changes nothing; the build is the only thing it writes, and `CARGO_TARGET_DIR` moves it.

One thing it cannot see is whether Apple will notarize: the key for that lives only in the repository's secrets. `gh workflow run notary-check && gh run watch` asks Apple in a few seconds. A refusal with `HTTP status code: 403. A required agreement is missing or has expired` means the Apple Developer account has an agreement to accept, or its membership has lapsed: the Account Holder signs in at [developer.apple.com/account](https://developer.apple.com/account) and clears it. The release workflow asks the same question before it builds; if it stopped there, re-run it once the account is in order (`gh run rerun <run id>`). The tag stays where it is.

## Alpha builds

An alpha is `main` as GitHub has it, built, signed and notarized as a release is, and out at once, with no draft. Copies get alphas when Settings → App updates is on Alpha, and take a release too when it is newer than their alpha. Nothing goes back a version: a copy switched back to Stable stays on its alpha until the next release.

```bash
git push origin main
just alpha        # gh workflow run release-macos.yml --ref main
gh run watch
```

The run builds the next patch's pre-release, numbered by the commits since the release `main` names: with `main` at 0.7.0, twelve commits past `app-v0.7.0` build `0.7.1-alpha.12`. It writes that version into its own checkout only. It stops when `main` is that release itself, and when the version `main` names has no tag yet: cut alphas once a release is tagged and published, which is when `main` is pushed anyway.

Every alpha replaces the files of one release, tagged `alpha` and always a pre-release. The first run makes it, and its tag never moves.

| Asset | |
|---|---|
| `alpha.json` | The alpha feed, in `latest.json`'s form, read by copies on Alpha. |
| `Jiji_<version>_darwin_aarch64.app.tar.gz` | The update archive it names. The run deletes the older ones. |
| `Jiji_alpha_darwin_aarch64.dmg` | The current alpha as a download: `https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_darwin_aarch64.dmg`. |

GitHub never makes a pre-release the latest release, and no alpha file has a release file's name, so copies on Stable and the download link never see an alpha. Keep the Alpha release a pre-release, and keep the repository's immutable releases off: each alpha replaces the release's files.

To pull a bad alpha, delete its manifest (`gh release delete-asset alpha alpha.json --yes`): copies stop finding it, and the next alpha puts one back. A copy that already took it comes back through the latest release's DMG.

## Secrets

```txt
APPLE_CERTIFICATE
APPLE_CERTIFICATE_PASSWORD
APPLE_API_ISSUER
APPLE_API_KEY
APPLE_API_PRIVATE_KEY
TAURI_SIGNING_PRIVATE_KEY
TAURI_SIGNING_PRIVATE_KEY_PASSWORD
```

`APPLE_CERTIFICATE` is a base64-encoded Developer ID Application `.p12`, and `APPLE_CERTIFICATE_PASSWORD` the password it was exported with. The three `APPLE_API_*` secrets are an App Store Connect API key, for notarization.

The `TAURI_SIGNING_*` pair is the updater key. Jiji's first releases were built with Tauri, and every installed copy verifies an update against that key's public half, so the key and its format stay: it is a minisign key in the Tauri updater's wrapping, the workflow signs with Tauri's signer, and `latest.json` and the archive keep the layout that updater reads. The public key is `PUBKEY` in `crates/jiji-desktop/src/host/update.rs`. Losing the private key means no installed copy can update.
