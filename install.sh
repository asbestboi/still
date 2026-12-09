#!/usr/bin/env sh
# Build Still and install it for the current user (~/.local).
set -e
cd "$(dirname "$0")"
cargo build --release
ID=io.github.asbestboi.Still
install -Dm755 target/release/still "$HOME/.local/bin/still"
install -Dm644 packaging/linux/$ID.desktop "$HOME/.local/share/applications/$ID.desktop"
install -Dm644 packaging/linux/$ID.metainfo.xml "$HOME/.local/share/metainfo/$ID.metainfo.xml"
install -Dm644 assets/icon-256.png "$HOME/.local/share/icons/hicolor/256x256/apps/$ID.png"
# the launcher and icon of Still 0.7.1 and older
rm -f "$HOME/.local/share/applications/still.desktop" "$HOME/.local/share/icons/hicolor/256x256/apps/still.png"
echo "Installed: ~/.local/bin/still (make sure ~/.local/bin is on your PATH)"
