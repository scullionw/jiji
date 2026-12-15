# Linux and Windows alphas

Linux and Windows are **alpha only**. The [rolling prerelease](https://github.com/scullionw/jiji/releases/tag/alpha)
contains the native desktop and the `jiji` CLI. Install updates manually.
Start with **Try Demo** or a disposable checkout.

Download the package and signature from the same row. Keep them together.

| System | Download | Signature | SHA-256 |
| --- | --- | --- | --- |
| Ubuntu 24.04 x86-64 | [Debian package](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_amd64.deb) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_amd64.deb.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_amd64.deb.sha256) |
| Ubuntu 24.04 ARM64 | [Debian package](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_arm64.deb) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_arm64.deb.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_arm64.deb.sha256) |
| Linux x86-64 | [Portable tar.gz](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_x86_64.tar.gz) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_x86_64.tar.gz.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_x86_64.tar.gz.sha256) |
| Linux ARM64 | [Portable tar.gz](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_aarch64.tar.gz) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_aarch64.tar.gz.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_aarch64.tar.gz.sha256) |
| Windows x64 | [Portable ZIP](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_windows_x86_64.zip) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_windows_x86_64.zip.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_windows_x86_64.zip.sha256) |

## Verify a download

The commands below use [Minisign](https://jedisct1.github.io/minisign/)
to verify the whole package with [Jiji’s release key](jiji-release.pub)
(`368D6BB7A205446E`). The Mac updater has the same public key built in.
On Ubuntu, run `sudo apt install minisign`. On Windows, put the x86-64
`minisign.exe` on your PATH.

Run the commands in the download directory. If verification fails, stop.
The rolling alpha may have changed between downloads. Get a fresh pair
and verify again. The optional SHA-256 files help diagnose download errors.

## First launch

Keep the executables together. Open the desktop directly or run `jiji .`
in a checkout. Ctrl+K opens the command palette. Type **demo** for a
disposable example. Ctrl+/ shows shortcuts. If another Jiji session
has local desktop control enabled, `jiji .` can open the checkout in
that session. Set `JIJI_DESKTOP` to the full path of a separate desktop
executable if needed.

## Linux

Both builds target Ubuntu 24.04. Use glibc 2.39 or later with X11
or Wayland, a Vulkan driver, fontconfig, DejaVu fonts and Git.
A Wayland compositor must provide an input seat. To use X11 when both
are available, launch with `env -u WAYLAND_DISPLAY jiji-desktop`.

### Install on Ubuntu

```sh
package="jiji_alpha_$(dpkg --print-architecture).deb"
minisign -Vm "$package" -P RWRuRAWit2uNNkDyX/UQNtHo3BTYWe4zLwEtNmn+7aAs+LOTLaFbwmzQ &&
  sudo apt install "./$package"
```

This installs `jiji` and `jiji-desktop` in `/usr/bin` and adds Jiji to
the application menu. Install a newer package the same way. The package
has no maintainer scripts. Use `sudo apt remove jiji` to uninstall it.
Local profiles and repositories remain in place.

### Portable Linux archive

For a trial without administrator access, extract the archive. Both
formats contain the same two programs.

```sh
folder="Jiji_alpha_linux_$(uname -m)"
minisign -Vm "$folder.tar.gz" -P RWRuRAWit2uNNkDyX/UQNtHo3BTYWe4zLwEtNmn+7aAs+LOTLaFbwmzQ &&
  tar -xzf "$folder.tar.gz" &&
  "./$folder/bin/jiji-desktop"
```

Add the extracted `bin` directory to PATH. For desktop integration, copy
the included `share` files under `~/.local/share` and make both commands
available to the login session.

## Windows

Use x64 Windows 11 or a recent Windows 10 build with Direct3D 11 and
Git for Windows on PATH. The ZIP includes the C runtime. Keep checkouts
close to the drive root if Windows long paths are disabled.

The ZIP has a Minisign signature. The executables inside lack Authenticode
signatures, so Windows may show “Unknown publisher”.

Verify the ZIP in PowerShell before extracting it into a fresh directory.

```powershell
& {
    $ErrorActionPreference = "Stop"
    $zip = "Jiji_alpha_windows_x86_64.zip"
    minisign.exe -Vm $zip -P RWRuRAWit2uNNkDyX/UQNtHo3BTYWe4zLwEtNmn+7aAs+LOTLaFbwmzQ
    if ($LASTEXITCODE -ne 0) { throw "ZIP signature verification failed" }
    Expand-Archive $zip -DestinationPath .
    .\Jiji_alpha_windows_x86_64\jiji-desktop.exe
}
```

Add the extracted directory to PATH for `jiji.exe`. To upgrade, quit Jiji
and replace the whole folder with a freshly verified copy.

## Build from source

Use stable Rust. For the unmodified workspace, `cargo build --release
--locked -p jiji-cli -p jiji-desktop` puts the two binaries in
`target/release`. To make a local alpha package, run the steps below
**in a disposable checkout**. The first Python script edits `Cargo.toml`
and `Cargo.lock` there to give the build an `alpha.0` version.

### Linux

On Ubuntu 24.04, install the development packages, then build and
package as an ordinary user.

```sh
sudo apt-get install build-essential pkg-config git python3 libfontconfig1-dev libfreetype-dev \
  libxkbcommon-x11-dev libwayland-dev libx11-dev libxcb1-dev libvulkan1 \
  mesa-vulkan-drivers fonts-dejavu-core dpkg-dev
python3 scripts/alpha-version.py --preview
cargo build --release --locked -p jiji-cli -p jiji-desktop
python3 scripts/package-alpha.py --deb
```

The `--deb` option uses [dpkg-shlibdeps](https://manpages.debian.org/trixie/dpkg-dev/dpkg-shlibdeps.1.en.html)
and [dpkg-deb](https://manpages.debian.org/trixie/dpkg/dpkg-deb.1.en.html).
Leave it out to build just the portable archive in `target/alpha`.

### Windows

Use the Rust MSVC toolchain, Visual Studio C++ Build Tools, Windows SDK
and Python 3. Build on Windows to compile the Direct3D shaders. In a
fresh PowerShell session, link the C runtime into both programs.

```powershell
python scripts/alpha-version.py --preview
$env:RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release --locked --target x86_64-pc-windows-msvc -p jiji-cli -p jiji-desktop
python scripts/package-alpha.py --source target/x86_64-pc-windows-msvc/release
```

The [native workflow](../.github/workflows/desktop-alpha.yml) runs
the packaged binaries with isolated profiles and temporary repositories.

## Storage and differences

- Jiji keeps its profile under `$XDG_DATA_HOME/com.lauf.jiji` (by default
  `~/.local/share/com.lauf.jiji`) or `%LOCALAPPDATA%\com.lauf.jiji`.
  `JIJI_DATA_DIR` overrides the profile location.
- [Jujutsu configuration](https://docs.jj-vcs.dev/latest/config/) stays
  separate. The native Windows location is `%APPDATA%\jj`.
- Automatic updates, the launcher installer, AppKit spelling, Apple
  Intelligence, and ImageIO previews for AVIF and HEIC are Mac features.
  Editor and terminal detection on other systems looks for executables on PATH.
