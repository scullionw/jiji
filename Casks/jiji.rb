cask "jiji" do
  version "0.8.1"
  sha256 "6054e1ec2543e615870eb4a6c6a72d73688ad743312879eadca63dcb0b699b66"

  url "https://github.com/scullionw/jiji/releases/download/app-v#{version}/Jiji_darwin_aarch64.dmg"
  name "Jiji"
  desc "Desktop workbench for Jujutsu repositories"
  homepage "https://github.com/scullionw/jiji"

  auto_updates true
  depends_on arch: :arm64
  depends_on macos: :monterey

  app "Jiji.app"
end
