#!/usr/bin/env bash
# Print only validated Linux and Windows package names, one per line.
# Check contents without running them. Before publication also verify
# the signatures, the Mac release and the common version.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
key="$root/docs/jiji-release.pub"
sed -n 's/^const PUBKEY: \&str = "\(.*\)";/\1/p' "$root/crates/jiji-desktop/src/host/update.rs" |
  base64 --decode | cmp - "$key"
cd "$1"
packages=()
verify() {
  [[ -f "$1" && -s "$1" && ! -L "$1" && -f "$1.sha256" && ! -L "$1.sha256" ]]
  test "$(sha256sum "$1")" = "$(cat "$1.sha256")"
  packages+=("$1")
}
windows=Jiji_alpha_windows_x86_64
setup="$windows-setup.exe"
verify "$setup"
# Inno Setup pads its text resources with spaces to a fixed width.
setup_text() {
  exiftool -s3 "-EXE:$1" "$setup" | sed 's/ *$//'
}
build="$(setup_text ProductVersion)"
case "${2:-}" in
  --for-signing) version="$build" ;;
  '') version="$(jq -er '.version' alpha.json)" ;;
  *) exit 2 ;;
esac
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+-alpha\.[1-9][0-9]*$ ]]
test "$build" = "$version"
test "$(exiftool -s3 -EXE:MachineType# "$setup")" = "$((0x8664))"
test "$(setup_text FileDescription)" = "Jiji Setup"
verify "$windows.zip"
test "$(unzip -p "$windows.zip" "$windows/VERSION" | tr -d '\r')" = "jiji $version"
for arch in amd64 arm64; do
  deb="jiji_alpha_$arch.deb"
  verify "$deb"
  test "$(dpkg-deb -f "$deb" Package)" = jiji
  test "$(dpkg-deb -f "$deb" Architecture)" = "$arch"
  test "$(dpkg-deb -f "$deb" Version)" = "${version/-alpha./~alpha.}"
done
for arch in x86_64 aarch64; do
  rpm="jiji_alpha_$arch.rpm"
  verify "$rpm"
  test "$(rpm -qp --qf '%{NAME} %{ARCH} %{VERSION}-%{RELEASE}' "$rpm")" = \
    "jiji $arch ${version/-alpha./~alpha.}-1"
  base="Jiji_alpha_linux_$arch"
  verify "$base.tar.gz"
  test "$(tar -xOzf "$base.tar.gz" "$base/VERSION")" = "jiji $version"
done

if [[ "${2:-}" == --for-signing ]]; then
  printf '%s\n' "${packages[@]}"
  exit
fi
for package in "${packages[@]}"; do
  minisign -Vm "$package" -p "$key" >&2
done
archive="Jiji_${version}_darwin_aarch64.app.tar.gz"
test -s "$archive"
test -s Jiji_alpha_darwin_aarch64.dmg
test -s notes.md
jq -e --arg archive "$archive" '
  (.platforms | keys == ["darwin-aarch64"]) and
  (.platforms["darwin-aarch64"].url | endswith("/alpha/" + $archive)) and
  (.platforms["darwin-aarch64"].signature | length > 0)
' alpha.json >/dev/null
printf '%s\n' "${packages[@]}"
