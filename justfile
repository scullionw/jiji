# Build the release app bundle and install it into /Applications
install:
    scripts/bundle.sh
    rm -rf /Applications/Jiji.app
    ditto target/release/bundle/Jiji.app /Applications/Jiji.app
    @echo "Installed Jiji to /Applications"

# Build main, as GitHub has it, into an alpha (RELEASING.md)
alpha:
    gh workflow run release-macos.yml --ref main
    @echo "Started an alpha build of main; follow it with gh run watch"
