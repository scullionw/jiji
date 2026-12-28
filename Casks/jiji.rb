cask "jiji" do
  version "0.8.2"
  sha256 "4284b46202405b98ae0dd0e75438af553bc2a046e6ce52a7ec5ebf71345c307c"

  url "https://github.com/scullionw/jiji/releases/download/app-v#{version}/Jiji_darwin_aarch64.dmg"
  name "Jiji"
  desc "Desktop workbench for Jujutsu repositories"
  homepage "https://github.com/scullionw/jiji"

  auto_updates true
  depends_on arch: :arm64
  depends_on macos: :monterey

  app "Jiji.app"
end
