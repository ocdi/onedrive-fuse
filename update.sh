#!/bin/sh
# Build everything selected before changing any installed copies.
set -eu
usage() {
    echo 'Usage: ./update.sh [--release] [--profile NAME] [--service-only]'
    echo '       ./update.sh [--release] --desktop-only|--tray-only|--nautilus-only|--gnome-only'
    echo 'Update a mount service, the existing tray and installed user extensions.'
    echo '--desktop-only builds the tray and installs the Nautilus and GNOME Shell extensions.'
    echo '--gnome-only installs the download placement extension without rebuilding or remounting.'
    echo 'Only running services and trays are restarted. Files stays open.'
}

release=
profile=
mode=auto
while [ "$#" -gt 0 ]; do
    case "$1" in
        --release) release=--release ;;
        --service-only|--desktop-only|--tray-only|--nautilus-only|--gnome-only)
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
if [ "$mode" != auto ] && [ "$mode" != --service-only ] && [ -n "$profile" ]; then
    usage >&2
    exit 2
fi

cd "$(dirname "$0")"
data=${XDG_DATA_HOME:-"$HOME/.local/share"}
extension="$data/nautilus-python/extensions/onedrive_fuse.py"
target=${CARGO_TARGET_DIR:-gui/target}
client_target=${CARGO_TARGET_DIR:-target}
build=debug
if [ -n "$release" ]; then build=release; fi

# Only refresh existing user binaries. Never install over a link or pick an
# arbitrary executable from PATH (which may belong to a system package).
user_binary() {
    [ -f "$1" ] && [ -x "$1" ] && [ ! -L "$1" ] &&
        [ "$(head -c 4 "$1")" = "$(printf '\177ELF')" ]
}

set --
if [ "$mode" = auto ] || [ "$mode" = --tray-only ] || [ "$mode" = --desktop-only ]; then
    home=$(realpath "$HOME")
    for bin in "$HOME/.local/bin" "${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin"; do
        if ! user_binary "$bin/onedrive-fuse-tray"; then continue; fi
        bin=$(realpath "$bin")
        if [ "$bin/onedrive-fuse-tray" != "${1:-}" ]; then
            case "$bin" in "$home"/*) set -- "$@" "$bin/onedrive-fuse-tray" ;; esac
        fi
    done
fi

service=no
tray=no
nautilus=no
gnome=no
uuid=onedrive-download@ocdi.github.io
case "$mode" in
    auto)
        service=yes
        if [ -f "$extension" ]; then nautilus=yes; fi
        if [ -f "$data/gnome-shell/extensions/$uuid/metadata.json" ]; then gnome=yes; fi
        if [ "$nautilus" = yes ] || [ "$#" -gt 0 ] ||
            [ -x "$target/debug/onedrive-fuse-tray" ] || [ -x "$target/release/onedrive-fuse-tray" ]; then
            tray=yes
        fi ;;
    --service-only) service=yes ;;
    --desktop-only) tray=yes; nautilus=yes; gnome=yes ;;
    --gnome-only) gnome=yes ;;
    --tray-only) tray=yes ;;
    --nautilus-only) nautilus=yes ;;
esac

if [ "$nautilus" = yes ] || [ "$gnome" = yes ]; then
    case "$data" in /*) ;; *) echo 'XDG_DATA_HOME must be absolute' >&2; exit 2 ;; esac
fi
if [ "$tray" = yes ] || [ "$nautilus" = yes ]; then
    cargo build --locked ${release:+"$release"} --manifest-path gui/Cargo.toml --target-dir "$target"
    target=$(realpath "$target")
    helper="$target/$build/onedrive-fuse-tray"
    if [ ! -x "$helper" ]; then echo "Missing GTK helper: $helper" >&2; exit 1; fi
fi
if [ "$service" = yes ] || [ "$tray" = yes ]; then
    cargo build --locked ${release:+"$release"} --target-dir "$client_target"
    client="$(realpath "$client_target")/$build/onedrive-fuse"
    if [ ! -x "$client" ]; then echo "Missing client: $client" >&2; exit 1; fi
fi

if [ "$service" = yes ]; then
    "$client" ${profile:+"$profile"} service update
fi
if [ "$gnome" = yes ]; then
    sh gui/gnome/install.sh "$data"
    echo 'Installed OneDrive Download Placement. Sign out and back in to load it.'
    echo "To enable it, run: gnome-extensions enable $uuid"
fi
if [ "$nautilus" = yes ]; then
    sh nautilus/install.sh "$data" "$helper"
    echo 'Updated the Nautilus extension, emblems and conflict dialog.'
    echo 'After file transfers finish, run nautilus -q and reopen Files to load the update.'
fi

replace_binary() (
    tmp=$(mktemp "$2.XXXXXXXX")
    trap 'rm -f "$tmp"' EXIT
    install -m700 "$1" "$tmp"
    mv -fT "$tmp" "$2"
    echo "Updated $2"
)

if [ "$tray" = yes ]; then
    echo "Built the tray: $helper"
    for copy do
        cli=${copy%-tray}
        if user_binary "$cli"; then replace_binary "$client" "$cli"; fi
        replace_binary "$helper" "$copy"
    done
    if ! /usr/bin/python3 -I gui/restart_tray.py "$target" "$helper" "$@"; then
        echo "Could not reload the tray automatically. If it is running, choose Quit tray and reopen $helper." >&2
    fi
fi
