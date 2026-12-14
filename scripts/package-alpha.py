#!/usr/bin/env python3
"""Package a native Linux or Windows alpha without signing or publishing it."""
import argparse
import hashlib
from pathlib import Path
import platform
import re
import shutil
import struct
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
ALPHA = re.compile(r"\d+\.\d+\.\d+-alpha\.\d+")


def icon():
    """The existing 256-point PNG in the app's icon set."""
    data = (ROOT / "crates/jiji-desktop/resources/icon.icns").read_bytes()
    pos = 8
    while pos + 8 <= len(data):
        kind, length = struct.unpack_from(">4sI", data, pos)
        if length < 8 or pos + length > len(data):
            break
        if kind == b"ic08" and data[pos + 8:pos + 12] == b"\x89PNG":
            return data[pos + 8:pos + length]
        pos += length
    raise ValueError("Missing PNG in icon.icns")


def checksum(archive):
    digest = hashlib.sha256()
    with archive.open("rb") as source:
        for part in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(part)
    line = f"{digest.hexdigest()}  {archive.name}"
    (archive.parent / (archive.name + ".sha256")).write_bytes((line + "\n").encode("ascii"))
    print(line)


def debian(base, out, arch, version):
    """Package the verified portable pair without running an install script."""
    machine = {"x86_64": "amd64", "aarch64": "arm64"}.get(arch)
    if machine != subprocess.check_output(["dpkg", "--print-architecture"], text=True).strip():
        raise ValueError(f"Expected native Debian tools for {arch}")
    # Debian sorts '~' before the corresponding final release.
    release = version.replace("-alpha.", "~alpha.")
    subprocess.run(["dpkg", "--validate-version", release], check=True)
    directory = base.parent
    metadata = directory / "debian"
    stage = metadata / "jiji"
    docs = stage / "usr/share/doc/jiji"
    (stage / "usr").mkdir(parents=True)
    # The portable archive has already been written. The staged tree is
    # temporary, and renaming saves copying the two executables again.
    (base / "bin").rename(stage / "usr/bin")
    (base / "share").rename(stage / "usr/share")
    docs.mkdir(parents=True)
    (base / "LICENSE").rename(docs / "copyright")
    (base / "platforms.md").rename(docs / "platforms.md")
    count_kb = sum((p.stat().st_size + 1023) // 1024 if p.is_file() else 1
                   for p in stage.rglob("*"))

    maintainer = "Jiji contributors <scullionw@users.noreply.github.com>"
    description = "desktop workbench and CLI for Jujutsu repositories"
    (metadata / "control").write_text(
        "Source: jiji\nSection: devel\nPriority: optional\n"
        f"Maintainer: {maintainer}\n\nPackage: jiji\nArchitecture: any\n"
        f"Description: {description}\n")
    # Let the build system read the symbol versions used by the actual
    # executables. GPUI also loads graphics and font libraries at runtime.
    control = stage / "DEBIAN"
    control.mkdir()
    deps = subprocess.check_output(
        ["dpkg-shlibdeps", "-O", "debian/jiji/usr/bin/jiji", "debian/jiji/usr/bin/jiji-desktop"],
        cwd=directory, text=True)
    linked = next((line.split("=", 1)[1] for line in deps.splitlines()
                   if line.startswith("shlibs:Depends=")), None)
    if not linked:
        raise ValueError("dpkg-shlibdeps found no runtime dependencies")
    (control / "control").write_text(
        f"Package: jiji\nVersion: {release}\nArchitecture: {machine}\n"
        f"Section: devel\nPriority: optional\nMaintainer: {maintainer}\n"
        f"Installed-Size: {count_kb}\nHomepage: https://jijiworkbench.com/\n"
        "Bugs: https://github.com/scullionw/jiji/issues\n"
        f"Depends: {linked}, git, fontconfig, fonts-dejavu-core, libvulkan1, libx11-6, libwayland-client0\n"
        "Recommends: mesa-vulkan-drivers | vulkan-icd, xdg-utils\n"
        f"Description: {description}\n"
        " Review diffs, rewrite a stack of changes and coordinate pull requests.\n"
        " This development build includes jiji-desktop and the jiji command.\n")
    # A restrictive umask on the build host must not make the installed
    # executables or their containing directories private to root.
    stage.chmod(0o755)
    for node in stage.rglob("*"):
        node.chmod(0o755 if node.is_dir() or node.parent == stage / "usr/bin" else 0o644)
    # A fixed download URL on the rolling alpha. The control file carries
    # the actual version for apt upgrades.
    archive = out / f"jiji_alpha_{machine}.deb"
    subprocess.run(["dpkg-deb", "--build", "--root-owner-group", "-Zxz", "-z4", stage, archive],
                   check=True)
    checksum(archive)


def package(source, out, build_deb, version):
    system = platform.system().lower()
    if system not in ("windows", "linux"):
        raise SystemExit("Run on the destination OS to verify the binaries.")
    arch = {"AMD64": "x86_64", "arm64": "aarch64", "ARM64": "aarch64"}.get(
        platform.machine(), platform.machine())
    windows = system == "windows"
    if (system, arch) not in {("windows", "x86_64"), ("linux", "x86_64"), ("linux", "aarch64")}:
        raise SystemExit(f"Unsupported platform: {system} {arch}")
    if build_deb and windows:
        raise SystemExit("--deb requires Linux.")
    if not ALPHA.fullmatch(version):
        raise ValueError(f"Expected an alpha version, got {version!r}")
    suffix = ".exe" if windows else ""
    name = f"Jiji_alpha_{system}_{arch}"
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as directory:
        base = Path(directory) / name
        commands = base if windows else base / "bin"
        commands.mkdir(parents=True)
        for binary in ("jiji", "jiji-desktop"):
            shutil.copy2(source / (binary + suffix), commands)
            reported = subprocess.check_output(
                [commands / (binary + suffix), "--version"], text=True, timeout=30)
            if reported.strip() != f"jiji {version}":
                raise ValueError(f"{binary} reported {reported!r}, expected jiji {version}")
        (base / "VERSION").write_text(f"jiji {version}\n")
        for doc in ("LICENSE", "README.md", "docs/platforms.md"):
            shutil.copy2(ROOT / doc, base)
        if not windows:
            apps = base / "share/applications"
            icons = base / "share/icons/hicolor/256x256/apps"
            apps.mkdir(parents=True)
            icons.mkdir(parents=True)
            (apps / "com.lauf.jiji.desktop").write_text(
                "[Desktop Entry]\nType=Application\nName=Jiji\n"
                "Comment=Work with Jujutsu repositories\nExec=jiji-desktop %f\n"
                "Icon=com.lauf.jiji\nStartupWMClass=com.lauf.jiji\n"
                "Terminal=false\nCategories=Development;RevisionControl;\n")
            (icons / "com.lauf.jiji.png").write_bytes(icon())
        archive = Path(shutil.make_archive(str(out / name), "zip" if windows else "gztar",
                                         root_dir=directory, base_dir=name))
        checksum(archive)
        if build_deb:
            debian(base, out, arch, version)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=ROOT / "target/release")
    parser.add_argument("--out", type=Path, default=ROOT / "target/alpha")
    parser.add_argument("--deb", action="store_true", help="Also build a Debian package on Linux")
    options = parser.parse_args()
    cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    expected = re.search(r'^version = "(.+)"$', cargo, re.M).group(1)
    package(options.source.resolve(), options.out.resolve(), options.deb, expected)
