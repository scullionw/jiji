# Linux and Windows alphas

The [rolling prerelease](https://github.com/scullionw/jiji/releases/tag/alpha)
includes the Jiji desktop and the `jiji` command. Linux and Windows
are **alpha only**. Install updates manually.

- **[Windows](#windows)** — download the x64 ZIP and extract it into a fresh folder.
- **[Linux](#linux)** — choose an Ubuntu package or portable archive.
  Run `uname -m` if you’re unsure. `x86_64` means x86-64 and `aarch64` means ARM64.

## Downloads

Save the package and signature from the same row to the same folder.
Follow the [verification steps](#verify-a-download) before installing.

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
On Ubuntu, run `sudo apt install minisign`. On Fedora, run
`sudo dnf install minisign`. On Windows, put the x86-64 `minisign.exe`
on your PATH.

Run the commands in the download directory. If verification fails, stop.
The rolling alpha may have changed between downloads. Get a fresh pair
and verify again. The optional SHA-256 files help diagnose download errors.

## Windows

Use x64 Windows 11 or a recent Windows 10 build with Direct3D 11 and
Git for Windows on PATH. Keep checkouts close to the drive root if Windows
long paths are disabled.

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

## Linux

[Download the package and signature](#downloads) for your processor.
The Ubuntu package installs `jiji` and `jiji-desktop` in `/usr/bin` and
adds **Jiji** to the applications menu. For other distributions, see
[Portable downloads](#portable-downloads).

### Ubuntu

```sh
package="jiji_alpha_$(dpkg --print-architecture).deb"
minisign -Vm "$package" -P RWRuRAWit2uNNkDyX/UQNtHo3BTYWe4zLwEtNmn+7aAs+LOTLaFbwmzQ &&
  sudo apt install "./$package"
```

To update, quit Jiji and install the newer package the same way.
To uninstall, run `sudo apt remove jiji`. Your profile and repositories
stay in place.

Both builds target glibc 2.39 or later with X11 or Wayland, a Vulkan
driver, fontconfig, DejaVu fonts and Git. A Wayland compositor must
provide an input seat. To use X11 when both are available, launch with
`env -u WAYLAND_DISPLAY jiji-desktop`.

## First launch

Choose **Try Demo** for a disposable repository or run `jiji .` in a
checkout. Ctrl+K opens the command palette. Ctrl+/ shows shortcuts.
If another Jiji session has local desktop control enabled, `jiji .`
can open the checkout in that session. Set `JIJI_DESKTOP` to the
full path of a separate desktop executable if needed.

## Portable downloads

[Download a portable archive](#downloads) to manage the program files
yourself. [Verify the download](#verify-a-download) before extracting.

On Windows, extract the ZIP into a fresh directory and run
`jiji-desktop.exe`. On Linux, use the following commands.

```sh
folder="Jiji_alpha_linux_$(uname -m)"
minisign -Vm "$folder.tar.gz" -P RWRuRAWit2uNNkDyX/UQNtHo3BTYWe4zLwEtNmn+7aAs+LOTLaFbwmzQ &&
  tar -xzf "$folder.tar.gz" &&
  "./$folder/bin/jiji-desktop"
```

Keep the executables together. Add their directory to PATH for the CLI.
To update, quit Jiji and replace the extracted copy.

## Build from source

Use stable Rust. For the unmodified workspace, `cargo build --release
--locked -p jiji-cli -p jiji-desktop` puts the two binaries in
`target/release`. To make a local alpha package, run the steps below
**in a disposable checkout**. The first Python script edits `Cargo.toml`
and `Cargo.lock` there to give the build an `alpha.0` version. Packages
and checksums go in `target/alpha`. Local builds are unsigned.

### Build on Linux

On Ubuntu 24.04, install the development packages, then build and
package as an ordinary user.

```sh
sudo apt-get install build-essential pkg-config git python3 libfontconfig1-dev libfreetype-dev \
  libxkbcommon-x11-dev libwayland-dev libx11-dev libxcb1-dev libvulkan1 \
  mesa-vulkan-drivers fonts-dejavu-core dpkg-dev rpm
python3 scripts/alpha-version.py --preview
cargo build --release --locked -p jiji-cli -p jiji-desktop
python3 scripts/package-alpha.py --deb --rpm
```

The `--deb` and `--rpm` flags select additional package formats.
Omit both to build just the portable archive.

### Build on Windows

Use the Rust MSVC toolchain, Visual Studio C++ Build Tools, Windows SDK,
Python 3 and [Inno Setup 7](https://jrsoftware.org/inno-setup/downloads).
Put `ISCC.exe` on PATH or set `$env:ISCC` to its full path. Build on
Windows to compile the Direct3D shaders. In a fresh PowerShell session,
link the C runtime into both programs.

```powershell
python scripts/alpha-version.py --preview
$env:RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release --locked --target x86_64-pc-windows-msvc -p jiji-cli -p jiji-desktop
python scripts/package-alpha.py --source target/x86_64-pc-windows-msvc/release
```

The [native workflow](../.github/workflows/desktop-alpha.yml) tests
the installed programs with isolated profiles and temporary repositories.

## Storage and differences

- Jiji keeps its profile under `$XDG_DATA_HOME/com.lauf.jiji` (by default
  `~/.local/share/com.lauf.jiji`) or `%LOCALAPPDATA%\com.lauf.jiji`.
  `JIJI_DATA_DIR` overrides the profile location.
- [Jujutsu configuration](https://docs.jj-vcs.dev/latest/config/) stays
  separate. The native Windows location is `%APPDATA%\jj`.
- Automatic updates, the in-app CLI installer, AppKit spelling, Apple
  Intelligence, and ImageIO previews for AVIF and HEIC are Mac features.
  Editor and terminal detection on other systems looks for executables on PATH.
