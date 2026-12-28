# Linux and Windows alphas

Choose an installer for your system. Each one includes the Jiji desktop
and the `jiji` command. Linux and Windows are **alpha only**. Install
updates manually from the [rolling prerelease](https://github.com/scullionw/jiji/releases/tag/alpha).

- **[Windows](#windows)** — use the x64 installer and open Jiji from Start.
- **[Linux](#linux)** — choose the Ubuntu or Fedora package for your processor.
  Run `uname -m` if you’re unsure. `x86_64` means x86-64 and `aarch64` means ARM64.

## Downloads

Save the installer and signature from the same row to the same folder.
Follow the [verification steps](#verify-a-download) before installing.

| System | Download | Signature | SHA-256 |
| --- | --- | --- | --- |
| Windows x64 | [Jiji Setup (.exe)](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_windows_x86_64-setup.exe) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_windows_x86_64-setup.exe.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_windows_x86_64-setup.exe.sha256) |
| Ubuntu 24.04 x86-64 | [Ubuntu package (.deb)](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_amd64.deb) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_amd64.deb.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_amd64.deb.sha256) |
| Ubuntu 24.04 ARM64 | [Ubuntu package (.deb)](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_arm64.deb) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_arm64.deb.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_arm64.deb.sha256) |
| Fedora 44 x86-64 | [Fedora package (.rpm)](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_x86_64.rpm) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_x86_64.rpm.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_x86_64.rpm.sha256) |
| Fedora 44 ARM64 | [Fedora package (.rpm)](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_aarch64.rpm) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_aarch64.rpm.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/jiji_alpha_aarch64.rpm.sha256) |

[Portable downloads](#portable-downloads) are also available.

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

1. [Download Setup and its signature](#downloads), then verify Setup in
   PowerShell. Windows may show “Unknown publisher” because
   Setup and the installed programs have no Authenticode signature.

   ```powershell
   minisign.exe -Vm Jiji_alpha_windows_x86_64-setup.exe -P RWRuRAWit2uNNkDyX/UQNtHo3BTYWe4zLwEtNmn+7aAs+LOTLaFbwmzQ
   ```

2. Double-click **Jiji_alpha_windows_x86_64-setup.exe**. Setup installs
   Jiji for your account in `%LOCALAPPDATA%\Programs\Jiji` without an
   administrator prompt. Leave **Add the jiji command to my PATH** checked
   to use `jiji` in a new terminal. The desktop shortcut is optional.
3. Choose **Finish** to launch Jiji. Next time, search for **Jiji** in Start.

To update, quit Jiji and run the newer installer. To uninstall, open
**Settings → Apps → Installed apps** and choose **Jiji → Uninstall**.
Your profile and repositories stay in place.

**Moving from the ZIP?** Quit the portable copy first. Setup uses the
same profile. Remove the old extracted folder from PATH if you added it.
Open a new terminal and run `where.exe jiji` to check which copy runs.
You can delete the old program files once you’ve checked the installed copy.

## Linux

[Download the package and signature](#downloads) for your distribution
and processor. Open the verified package with your distribution’s software
installer or use the commands below. Both packages install `jiji` and
`jiji-desktop` in `/usr/bin` and add **Jiji** to the applications menu.

### Ubuntu

```sh
package="jiji_alpha_$(dpkg --print-architecture).deb"
minisign -Vm "$package" -P RWRuRAWit2uNNkDyX/UQNtHo3BTYWe4zLwEtNmn+7aAs+LOTLaFbwmzQ &&
  sudo apt install "./$package"
```

### Fedora

```sh
package="jiji_alpha_$(uname -m).rpm"
minisign -Vm "$package" -P RWRuRAWit2uNNkDyX/UQNtHo3BTYWe4zLwEtNmn+7aAs+LOTLaFbwmzQ &&
  sudo dnf install "./$package"
```

To update, quit Jiji and install the newer package the same way.
To uninstall, run `sudo apt remove jiji` or `sudo dnf remove jiji`.
Your profile and repositories stay in place.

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

Use these only if you want to manage the program files yourself.
[Verify the download](#verify-a-download) before extracting. On Windows,
substitute the ZIP filename in the PowerShell command above.

| System | Download | Signature | SHA-256 |
| --- | --- | --- | --- |
| Windows x64 | [Portable ZIP](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_windows_x86_64.zip) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_windows_x86_64.zip.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_windows_x86_64.zip.sha256) |
| Linux x86-64 | [Portable tar.gz](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_x86_64.tar.gz) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_x86_64.tar.gz.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_x86_64.tar.gz.sha256) |
| Linux ARM64 | [Portable tar.gz](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_aarch64.tar.gz) | [Minisign](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_aarch64.tar.gz.minisig) | [Checksum](https://github.com/scullionw/jiji/releases/download/alpha/Jiji_alpha_linux_aarch64.tar.gz.sha256) |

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
