# Linux and Windows beta

The beta builds use the same Rust workbench, jj backend and CLI as the
Mac app. The archives are unsigned development artifacts. Build locally or
download the pair and checksum from a trusted revision of the **Desktop
beta** workflow. The workflow uploads artifacts to the run. It never
publishes a release or changes the Mac update feed.

Keep the two executables together. Open the desktop directly or run
`jiji .` in a checkout. Ctrl+K opens the command palette. Type **demo**
and press Enter for a disposable example. Ctrl+/ shows shortcuts.
If another Jiji session has local desktop control enabled, `jiji .`
can open the checkout in that session. Set `JIJI_DESKTOP` to the full path
of a separate desktop executable if needed.

## Linux

A recent glibc distribution with X11 or Wayland, Vulkan, fontconfig,
DejaVu fonts and Git is recommended. A Wayland compositor must provide
an input seat. For a minimal session with X11 available, launch with
`env -u WAYLAND_DISPLAY jiji-desktop` to choose X11.

### Install on Ubuntu

The Linux runs of the [desktop beta workflow](../.github/workflows/beta.yml)
build on [Ubuntu 24.04 for x86-64 and ARM64](https://docs.github.com/en/actions/reference/runners/github-hosted-runners).
Download the artifact for your architecture from a trusted run and
unzip it to a new folder. In that folder, check the hashes, then choose
the package for your machine. A checksum detects a damaged download.
These builds have no publisher signature.

```sh
sha256sum -c ./*.sha256
sudo apt install ./jiji_*_"$(dpkg --print-architecture)".deb
```

This installs `jiji` and `jiji-desktop` in `/usr/bin` and adds Jiji to
the desktop application menu. The package has no maintainer scripts.
Use `sudo apt remove jiji` to uninstall it. Local profiles and repositories
remain in place. For a trial without administrator access, unpack the
portable archive instead. Both formats contain the same two programs.

### Build and package

On Ubuntu 24.04, install the development packages if building from source.

```sh
sudo apt-get install build-essential pkg-config git libfontconfig1-dev libfreetype-dev \
  libxkbcommon-x11-dev libwayland-dev libx11-dev libxcb1-dev libvulkan1 \
  mesa-vulkan-drivers fonts-dejavu-core dpkg-dev
cargo build --release --locked -p jiji-cli -p jiji-desktop
python3 scripts/package-beta.py --deb
```

Packaging runs as a normal user. The `--deb` option reads linked library
requirements with [dpkg-shlibdeps](https://manpages.debian.org/trixie/dpkg-dev/dpkg-shlibdeps.1.en.html)
and builds the package with [dpkg-deb](https://manpages.debian.org/trixie/dpkg/dpkg-deb.1.en.html).
The build number defaults to zero. The workflow uses its run number.
Leave out `--deb` to build just the portable archive under `target/beta`.

### Portable Linux archive

Verify the archive in its download folder with
`sha256sum -c Jiji_beta_linux_x86_64.tar.gz.sha256` (adjust the
architecture if necessary), then extract it. Add the extracted `bin`
directory to PATH. For desktop integration, copy the included `share`
files under `~/.local/share` and make both commands available to the login
session. To run the live CLI and desktop integration test from source,
install Xvfb and xauth, then use
`xvfb-run -a python3 scripts/test-control.py --windowed`.

## Windows

Use 64-bit Windows with Direct3D 11 and Git for Windows on PATH. Check
`Get-FileHash .\Jiji_beta_windows_x86_64.zip -Algorithm SHA256` against
the accompanying checksum, extract the whole folder, and launch
`jiji-desktop.exe`. Add its directory to PATH for `jiji.exe`.

To build from source use a recent stable Rust MSVC toolchain with Visual
Studio C++ Build Tools and the Windows SDK. Build on Windows for release
shaders. A cross-check alone cannot validate the Direct3D renderer.

```powershell
cargo build --release --locked -p jiji-cli -p jiji-desktop
python scripts/package-beta.py
```

## Storage and differences

- Jiji keeps its profile under `$XDG_DATA_HOME/com.lauf.jiji` (by default
  `~/.local/share/com.lauf.jiji`) or `%LOCALAPPDATA%\com.lauf.jiji`.
  `JIJI_DATA_DIR` overrides the profile location.
- [Jujutsu configuration](https://docs.jj-vcs.dev/latest/config/) stays
  separate. The native Windows location is `%APPDATA%\jj`.
- Update by installing a newer package or replacing the extracted pair
  together. Automatic updates,
  the launcher installer, AppKit spelling, Apple Intelligence, and
  ImageIO previews for AVIF and HEIC are Mac features. Editor and terminal
  detection on other systems looks for executables on PATH.
- Use a disposable checkout for first trials. A backup or a fresh clone
  is especially useful before testing operations that change history.
