#!/usr/bin/env bash
# Check the files downloaded by the Linux publisher without running them.
set -euo pipefail
cd "$1"
version="$(jq -er '.version' alpha.json)"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+-alpha\.[1-9][0-9]*$ ]]
archive="Jiji_${version}_darwin_aarch64.app.tar.gz"
test -s "$archive"
test -s Jiji_alpha_darwin_aarch64.dmg
test -s notes.md
jq -e --arg archive "$archive" '
  (.platforms | keys == ["darwin-aarch64"]) and
  (.platforms["darwin-aarch64"].url | endswith("/alpha/" + $archive)) and
  (.platforms["darwin-aarch64"].signature | length > 0)
' alpha.json >/dev/null

verify() {
  test -s "$1"
  test "$(sha256sum "$1")" = "$(cat "$1.sha256")"
  echo "Verified $1"
}
for arch in amd64 arm64; do
  deb="jiji_alpha_$arch.deb"
  verify "$deb"
  test "$(dpkg-deb -f "$deb" Architecture)" = "$arch"
  test "$(dpkg-deb -f "$deb" Version)" = "${version/-alpha./~alpha.}"
done
for arch in x86_64 aarch64; do
  base="Jiji_alpha_linux_$arch"
  verify "$base.tar.gz"
  test "$(tar -xOzf "$base.tar.gz" "$base/VERSION")" = "jiji $version"
done
base=Jiji_alpha_windows_x86_64
verify "$base.zip"
test "$(unzip -p "$base.zip" "$base/VERSION" | tr -d '\r')" = "jiji $version"
