#!/bin/sh
# Install files only. GNOME Shell extension enablement belongs to each user.
set -eu
case "${1:-}" in
    /*) ;;
    *) echo 'Expected an absolute data directory' >&2; exit 2 ;;
esac
uuid=onedrive-download@ocdi.github.io
dest="$1/gnome-shell/extensions/$uuid"
cd "$(dirname "$0")"
for file in extension.js metadata.json; do
    install -Dm644 "$uuid/$file" "$dest/$file"
done
