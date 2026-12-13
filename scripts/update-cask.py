"""Pin the tap to a published stable DMG after verifying its digest locally."""

import hashlib
import json
from pathlib import Path
import re
import sys


def main(path, release):
    root = Path(__file__).resolve().parents[1]
    match = re.search(r'(?m)^version = "(\d+\.\d+\.\d+)"$', (root / "Cargo.toml").read_text())
    if not match:
        raise SystemExit("Expected a stable workspace version")
    version = match[1]
    tag = "app-v" + version
    if release["draft"] or release["prerelease"] or release["tag_name"] != tag:
        raise SystemExit(f"Expected published release {tag}")
    name = "Jiji_darwin_aarch64.dmg"
    url = f"https://github.com/scullionw/jiji/releases/download/{tag}/{name}"
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    if not any(
        asset["browser_download_url"] == url and asset["digest"] == "sha256:" + digest
        for asset in release["assets"]
    ):
        raise SystemExit(f"The file does not match {url}")
    cask = root / "Casks" / "jiji.rb"
    before = cask.read_text()
    after = before
    for key, value in [("version", version), ("sha256", digest)]:
        after, count = re.subn(rf'(?m)^  {key} "[^"]+"$', f'  {key} "{value}"', after)
        if count != 1:
            raise SystemExit(f"Expected exactly one {key} in {cask}")
    if before != after:
        cask.write_text(after)
    print(f"{version}  {digest}")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Pipe the GitHub release JSON into scripts/update-cask.py <path to DMG>")
    main(Path(sys.argv[1]), json.load(sys.stdin))
