#!/usr/bin/env python3
"""Give every platform the same prerelease version in a build checkout."""
import argparse
from pathlib import Path
import re
import subprocess


def stamp(root, preview=False):
    manifest = root / "Cargo.toml"
    lock = root / "Cargo.lock"
    cargo = manifest.read_text(encoding="utf-8")
    locked = lock.read_text(encoding="utf-8")
    match = re.search(r'^\[workspace\.package\]\nversion = "((\d+\.\d+)\.(\d+))"$', cargo, re.M)
    if not match:
        raise ValueError("Expected a stable workspace version")
    base, series, patch = match.groups()
    count = 0
    if not preview:
        count = int(subprocess.check_output(
            ["git", "rev-list", "--count", f"app-v{base}..HEAD"], cwd=root, text=True))
        if count <= 0:
            raise ValueError(f"Nothing new since app-v{base}")
    version = f"{series}.{int(patch) + 1}-alpha.{count}"
    # Keep --locked builds possible without updating any registry packages.
    for crate in ("jiji-cli", "jiji-core", "jiji-desktop", "jiji-forge"):
        prefix = f'name = "{crate}"\nversion = "'
        original = f'{prefix}{base}"'
        if locked.count(original) != 1:
            raise ValueError(f"Expected {crate} {base} in Cargo.lock")
        locked = locked.replace(original, f'{prefix}{version}"')
    lock.write_text(locked, encoding="utf-8")
    manifest.write_text(cargo[:match.start(1)] + version + cargo[match.end(1):], encoding="utf-8")
    return version


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--preview", action="store_true",
                        help="Use alpha.0 for a local or pull request build without release tags")
    args = parser.parse_args()
    print(stamp(Path(__file__).resolve().parents[1], args.preview))
