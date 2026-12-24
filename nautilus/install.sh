#!/bin/sh
# Install the provider and its matching GTK emblems together.
set -eu
cd "$(dirname "$0")"
data=${1:-${XDG_DATA_HOME:-"$HOME/.local/share"}}
install -Dm644 -t "$data/icons/hicolor/scalable/emblems" icons/onedrive-fuse-*.svg
install -Dm644 -t "$data/nautilus-python/extensions" onedrive_fuse.py
