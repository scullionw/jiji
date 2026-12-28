# Releasing Jiji

Stable desktop releases are for Apple Silicon Macs. The [alpha channel](#alpha-builds)
also carries [Linux and Windows packages](docs/platforms.md) with detached
Minisign signatures.
Only the Mac app has an automatic updater.

## Stable macOS releases

Jiji ships outside the Mac App Store through GitHub Releases. Pushing an `app-v*` tag starts `.github/workflows/release-macos.yml`, which builds `Jiji.app` for Apple Silicon, signs and notarizes it, and drafts a release with:

| Asset | |
|---|---|
| `Jiji_darwin_aarch64.dmg` | The download. `https://github.com/scullionw/jiji/releases/latest/download/Jiji_darwin_aarch64.dmg` always serves the newest; the README and the website link to it. |
| `Jiji_darwin_aarch64.app.tar.gz` and `.sig` | What an installed copy downloads to update itself, and its signature. |
| `jiji-ssh-*` | [SSH helpers](docs/ssh.md) for stable releases. Verify all four assets in the draft. Their SHA-256 values are compiled into the signed client. |
| `latest.json` | The updater's manifest: the version, the notes, and where the archive is. It has one entry, `darwin-aarch64`. |

The Mac build targets Apple Silicon. If another architecture is ever added, it is a separate build with its own DMG, archive and manifest entry (`JIJI_TARGET` in `scripts/bundle.sh`), never a second half of a universal binary. An Intel install finds no entry for itself in the manifest and stays on 0.5.0, the last universal release.

The app binary `jiji-desktop` embeds the CLI from `crates/jiji-cli`.
The launcher forwards to that binary. A separately signed Swift helper
in the bundle, `jiji-describe`, handles Apple Intelligence requests.

Helper builds use native [GitHub-hosted runners](https://docs.github.com/en/actions/reference/runners/github-hosted-runners).
Linux x86-64, Linux ARM64 and Windows x64 jobs have read-only permissions.
The Linux jobs target musl and reject binaries with a dynamic loader or
shared library dependencies. Each runner executes its helper before upload.
The Mac job signs and notarizes the Apple Silicon helper. Keep the exact
uploaded bytes for the lifetime of that release. A replacement helper needs
a new build of the signed client. Alphas and development builds support
helpers installed from a trusted file or the host's PATH.

## Release flow

1. Set the new stable version under `[workspace.package]` in `Cargo.toml`.
   The four Jiji crates inherit it. Match `jiji-core` in
   `scripts/compare-review/Cargo.lock` so the comparison still builds
   with `--locked`. Leave the XIM compatibility version alone.
2. Add a matching `## <version> - <date>` section to `CHANGELOG.md`.
   Move the release notes there from Unreleased. The workflow uses that
   section for GitHub Releases and the app updater.
3. Verify the new build. Run the following blocks from the repository root
   in the same shell so the tools and cask use the same version.

```bash
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
tag="app-v$version"
cargo test --workspace
scripts/release-preflight "$tag"
open target/release/bundle/Jiji.app
```

After the preflight passes and the local app works, include the updated
lockfile in the release commit. Push the commit and tag from the release
branch to start the workflow.

```bash
git commit -m "release $version" -- Cargo.toml Cargo.lock scripts/compare-review/Cargo.lock CHANGELOG.md
git tag "$tag"
git push origin HEAD "$tag"
```

4. Inspect the draft and open its DMG. Check the installed copy and the
   four SSH helper assets before publishing.

```bash
downloads="$(mktemp -d)"
gh release download "$tag" --pattern '*.dmg' --dir "$downloads"
dmg="$downloads/Jiji_darwin_aarch64.dmg"
open "$dmg"
```

Keep a failed build in draft until the problem is resolved. Publishing
offers the update to installed copies and changes the latest download.

```bash
gh release edit "$tag" --draft=false --latest
```

5. Update the [cask](https://docs.brew.sh/Cask-Cookbook) in a separate
   commit on the default branch. Reuse the DMG you tested. The script
   checks its digest against the published asset and refuses drafts,
   prereleases and mismatched versions.

```bash
gh api "repos/scullionw/jiji/releases/tags/$tag" | python3 scripts/update-cask.py "$dmg"
ruby -c Casks/jiji.rb
git diff -- Casks/jiji.rb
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

An alpha builds `main` as GitHub has it and publishes immediately after
all three platforms pass. The Mac build is signed and notarized. Mac
copies on Settings → App updates → Alpha also take stable releases
newer than their alpha. A copy switched back to Stable stays on its
alpha until the next newer release.

Linux and Windows users verify and install updates manually. To
build and test those packages without publishing, run
`gh workflow run desktop-alpha.yml --ref main`. The [native jobs](.github/workflows/desktop-alpha.yml)
have read-only permissions. They run the workspace tests on all three
runners. On Windows, the job builds [Setup](crates/windows/jiji.iss) with a
checksum-pinned Inno Setup 7 compiler. It installs twice, checks Start,
Installed apps and PATH, compares the programs with the ZIP, exercises
the installed app and CLI, then checks removal and profile preservation.
On both Linux architectures the job tests the installed Ubuntu package
under X11, the portable archive under Wayland and the RPM in a clean
Fedora container.
Pull requests build a local `alpha.0` that cannot pass the publish check.

```bash
git push origin main
just alpha        # gh workflow run release-macos.yml --ref main
gh run watch
```

The [version script](scripts/alpha-version.py) numbers the next patch's
prerelease by commits since the release named in the workspace manifest.
Twelve commits past `app-v0.7.0` build `0.7.1-alpha.12`. Each runner
updates the manifest and lockfile in its own checkout only. The script
stops at the release itself or if the tag is missing.

Every alpha replaces the files of one release, tagged `alpha` and always a pre-release. The first run makes it, and its tag never moves.

| Asset | |
|---|---|
| `alpha.json` | The alpha feed, in `latest.json`'s form, read by copies on Alpha. |
| `Jiji_<version>_darwin_aarch64.app.tar.gz` | The update archive it names. The run deletes the older ones. |
| `Jiji_alpha_darwin_aarch64.dmg` | The current alpha as a download: `https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_darwin_aarch64.dmg`. |
| `Jiji_alpha_windows_x86_64-setup.exe` | Windows x64 per-user installer. Keep the AppId stable for in-place upgrades. |
| `jiji_alpha_{amd64,arm64}.deb` | Ubuntu 24.04 packages with the same binaries. A version such as `0.7.1~alpha.12` sorts before `0.7.1`. |
| `jiji_alpha_{x86_64,aarch64}.rpm` | Fedora 44 packages. The RPM version uses the same tilde convention. |
| `Jiji_alpha_windows_x86_64.zip` | Optional portable Windows desktop and CLI. |
| `Jiji_alpha_linux_{x86_64,aarch64}.tar.gz` | Optional portable Linux desktop and CLI. |
| `*.sha256` | A separate checksum for each Linux and Windows download. |
| `*.minisig` | A detached signature for each of those eight downloads. |

After all platforms pass, a [read-only job](.github/workflows/sign-desktop-alpha.yml)
checks the native packages and signs them with the Jiji release key.
Only the signing step in that job receives the private key. It uses the
same Tauri signer as the updater. Decoding the outer base64 layer gives
standard Minisign signatures. Verify them with [the public key](docs/jiji-release.pub).
The workflow checks all eight on Ubuntu and both Windows downloads again
on Windows. Each signature covers the whole download. The Windows installer
and executables have no Authenticode signatures.

The publisher [checks the full set](scripts/verify-alpha.sh) against the
Mac manifest before uploading. The manifest only contains the signed Mac
update. Stable tag builds skip the Linux and Windows desktop jobs.
The stable SSH helper builds are independent of the desktop packages.

Publish the alpha before deploying new download links on jijiworkbench.com.
In the separate `jiji-site` checkout, run `bun run build` and
`bun run check:downloads --live` against the published assets first.

To recover missing signatures while the original build artifacts still
exist, run `gh workflow run sign-desktop-alpha.yml --ref main -f run_id=RUN_ID`.
Use the successful `release-macos` run for the current packages. Recovery
checks the commit against main's history and each file against the public
prerelease digest. It produces a `jiji-alpha-signatures` artifact without
changing the release. Verify the signatures against current downloads
before uploading any missing `.minisig` files.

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
