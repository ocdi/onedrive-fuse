#!/bin/sh
# Build the checkout before changing the service or the Files extension.
set -eu
usage() {
    echo 'Usage: ./update.sh [--release] [--profile NAME] [--service-only]'
    echo '       ./update.sh [--release] --nautilus-only'
    echo 'Update a mount service and any user-installed Nautilus extension.'
    echo 'Only a running mount is restarted. Files stays open.'
}

release=
profile=
mode=auto
while [ "$#" -gt 0 ]; do
    case "$1" in
        --release) release=--release ;;
        --service-only|--nautilus-only)
            if [ "$mode" != auto ]; then usage >&2; exit 2; fi
            mode=$1 ;;
        --profile)
            if [ "$#" -lt 2 ] || [ -z "$2" ] || [ -n "$profile" ]; then
                usage >&2
                exit 2
            fi
            profile="--profile=$2"
            shift ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
    shift
done
if [ "$mode" = --nautilus-only ] && [ -n "$profile" ]; then
    usage >&2
    exit 2
fi

cd "$(dirname "$0")"
data=${XDG_DATA_HOME:-"$HOME/.local/share"}
extension="$data/nautilus-python/extensions/onedrive_fuse.py"
helper=
if [ "$mode" = --nautilus-only ] || { [ "$mode" = auto ] && [ -f "$extension" ]; }; then
    # A package-only installation must not acquire a shadowing user copy.
    case "$data" in /*) ;; *) echo 'XDG_DATA_HOME must be absolute' >&2; exit 2 ;; esac
    target=${CARGO_TARGET_DIR:-gui/target}
    cargo build --locked ${release:+"$release"} --manifest-path gui/Cargo.toml --target-dir "$target"
    build=debug
    if [ -n "$release" ]; then build=release; fi
    helper="$(realpath "$target")/$build/onedrive-fuse-tray"
    if [ ! -x "$helper" ]; then echo "Missing GTK helper: $helper" >&2; exit 1; fi
fi

if [ "$mode" != --nautilus-only ]; then
    cargo run --locked ${release:+"$release"} -- ${profile:+"$profile"} service update
fi
if [ -n "$helper" ]; then
    sh nautilus/install.sh "$data" "$helper"
    echo 'Updated the Nautilus extension, emblems and conflict dialog.'
    echo 'After file transfers finish, run nautilus -q and reopen Files to load the update.'
fi
