#!/usr/bin/env python3
"""Package a native Linux or Windows build without signing or publishing it."""
import argparse
import hashlib
from pathlib import Path
import platform
import shutil
import struct
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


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


def package(source, out):
    system = platform.system().lower()
    if system not in ("windows", "linux"):
        raise SystemExit("Run on the destination OS to verify the binaries.")
    arch = {"AMD64": "x86_64", "arm64": "aarch64", "ARM64": "aarch64"}.get(
        platform.machine(), platform.machine())
    windows = system == "windows"
    suffix = ".exe" if windows else ""
    name = f"Jiji_beta_{system}_{arch}"
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as directory:
        base = Path(directory) / name
        commands = base if windows else base / "bin"
        commands.mkdir(parents=True)
        for binary in ("jiji", "jiji-desktop"):
            shutil.copy2(source / (binary + suffix), commands)
        version = subprocess.check_output([commands / ("jiji" + suffix), "--version"], text=True)
        if not version.startswith("jiji "):
            raise ValueError("Unexpected executable")
        (base / "VERSION").write_text(version)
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
                "Icon=com.lauf.jiji\nTerminal=false\nCategories=Development;RevisionControl;\n")
            (icons / "com.lauf.jiji.png").write_bytes(icon())
        archive = Path(shutil.make_archive(str(out / name), "zip" if windows else "gztar",
                                         root_dir=directory, base_dir=name))
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    line = f"{digest}  {archive.name}"
    (out / (archive.name + ".sha256")).write_text(line + "\n")
    print(line)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=ROOT / "target/release")
    parser.add_argument("--out", type=Path, default=ROOT / "target/beta")
    options = parser.parse_args()
    package(options.source.resolve(), options.out.resolve())
