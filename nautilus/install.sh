#!/bin/sh
# Install the provider and its matching GTK emblems together.
set -eu
cd "$(dirname "$0")"
data=${1:-${XDG_DATA_HOME:-"$HOME/.local/share"}}
# Source installations may have no tray executable on the desktop's PATH.
# Package staging passes only a destination. update.sh supplies the exact build.
helper=${2:-}
if [ "$#" -eq 0 ] && [ -x ../gui/target/debug/pilvora-tray ]; then
    helper=../gui/target/debug/pilvora-tray
fi
if [ -n "$helper" ]; then
    install -DCm755 "$helper" "$data/nautilus-python/pilvora-tray"
fi
install -DCm644 -t "$data/icons/hicolor/scalable/emblems" icons/pilvora-*.svg
install -DCm644 -t "$data/nautilus-python/extensions" pilvora.py
