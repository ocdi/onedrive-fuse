#!/bin/sh
# Install the provider and its matching GTK emblems together.
set -eu
cd "$(dirname "$0")"
data=${1:-${XDG_DATA_HOME:-"$HOME/.local/share"}}
install -Dm644 -t "$data/icons/hicolor/scalable/emblems" icons/onedrive-fuse-*.svg
install -Dm644 -t "$data/nautilus-python/extensions" onedrive_fuse.py
# Source installations may have no tray executable on the desktop's PATH.
# Package staging passes a destination and already installs both binaries.
if [ "$#" -eq 0 ] && [ -x ../gui/target/debug/onedrive-fuse-tray ]; then
    install -Dm755 ../gui/target/debug/onedrive-fuse-tray "$data/nautilus-python/onedrive-fuse-tray"
fi
