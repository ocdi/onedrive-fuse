#!/usr/bin/env bash
# Build the two locked crates and package their shared desktop installation.
set -euo pipefail
cd "$(dirname "$0")/.."
umask 022

case "$(uname -m)" in
    x86_64) arch=x86_64; export PACKAGE_ARCH=amd64 ;;
    aarch64) arch=aarch64; export PACKAGE_ARCH=arm64 ;;
    *) echo "Unsupported Linux architecture" >&2; exit 1 ;;
esac

# A release tag may add a prerelease or build suffix to the Cargo version.
base=$(python3 - <<'PY'
import pathlib, tomllib
versions = [tomllib.loads(pathlib.Path(p).read_text())["package"]["version"]
            for p in ("Cargo.toml", "gui/Cargo.toml")]
if versions[0] != versions[1]:
    raise SystemExit("Set the same version in Cargo.toml and gui/Cargo.toml")
print(versions[0])
PY
)
version=${1:-$base${PACKAGE_SUFFIX:-}}
version=${version#v}
pattern='^([0-9]+\.[0-9]+\.[0-9]+)(-[a-zA-Z][a-zA-Z0-9]*(\.[a-zA-Z0-9]+)*)?(\+[a-zA-Z0-9]+(\.[a-zA-Z0-9]+)*)?$'
if [[ $# -gt 1 || ! $version =~ $pattern || ${BASH_REMATCH[1]} != "$base" ]]; then
    echo "Expected v$base with an optional suffix such as -rc.1 or +ocdi.1" >&2
    exit 2
fi
for tool in nfpm bsdtar desktop-file-validate objdump strip; do
    command -v "$tool" >/dev/null || { echo "Missing packaging tool: $tool" >&2; exit 1; }
done
stem="onedrive-fuse-$version-linux-$arch"
out="$PWD/dist/release"
mkdir -p "$out"
work=$(mktemp -d "$PWD/dist/.package.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
stage="$work/$stem"
desktop=io.github.ocdi.OneDriveFuse.desktop

desktop-file-validate "gui/$desktop"
cargo build --locked --release --target-dir "${CARGO_TARGET_DIR:-target}"
cargo build --locked --release --manifest-path gui/Cargo.toml --target-dir "${CARGO_TARGET_DIR:-gui/target}"
install -Dm755 "${CARGO_TARGET_DIR:-target}/release/onedrive-fuse" "$stage/bin/onedrive-fuse"
install -Dm755 "${CARGO_TARGET_DIR:-gui/target}/release/onedrive-fuse-tray" "$stage/bin/onedrive-fuse-tray"
strip --strip-unneeded "$stage"/bin/*
install -Dm644 "gui/$desktop" "$stage/share/applications/$desktop"
install -Dm644 gui/pilvora.svg "$stage/share/icons/hicolor/scalable/apps/${desktop%.desktop}.svg"
sh nautilus/install.sh "$stage/share"
sh gui/gnome/install.sh "$stage/share"
for doc in LICENSE README.md PRIVACY.md ROADMAP.md docs/*.md docs/adr/*.md docs/images/dolphin-*.png gui/pilvora.svg gui/README.md packaging/README.md; do
    install -Dm644 "$doc" "$stage/share/doc/onedrive-fuse/$doc"
done

# Use the highest glibc symbol version needed by either executable. A
# local build on a newer distro can have a higher floor than the CI build.
glibc=$(objdump -T "$stage"/bin/* | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sort -Vu | tail -1)
sed "s/@GLIBC_MIN@/${glibc#GLIBC_}/g" packaging/nfpm.yaml > "$work/nfpm.yaml"
(
    cd "$stage"
    # Debian and RPM sort ~rc.1 before the final release. Arch forbids '-'
    # in pkgver and uses a directly attached prerelease suffix.
    export PACKAGE_VERSION="${version/-/\~}"
    nfpm package -f "$work/nfpm.yaml" -p deb -t "$work/$stem.deb"
    nfpm package -f "$work/nfpm.yaml" -p rpm -t "$work/$stem.rpm"
    export PACKAGE_VERSION="${version/-/}"
    nfpm package -f "$work/nfpm.yaml" -p archlinux -t "$work/$stem.pkg.tar.zst"
)
tar -C "$work" --owner=0 --group=0 --numeric-owner -czf "$work/$stem.tar.gz" "$stem"

# Exercise the packaged binaries without a display, account or live mount.
# Compare the payloads to catch omissions and path changes in any format.
dpkg-deb -x "$work/$stem.deb" "$work/deb"
[[ $(dpkg-deb -f "$work/$stem.deb" Architecture) == "$PACKAGE_ARCH" ]]
[[ $(dpkg-deb -f "$work/$stem.deb" Version) == "${version/-/\~}-1" ]]
for kind in rpm pkg.tar.zst tar.gz; do
    mkdir "$work/$kind"
    bsdtar -xf "$work/$stem.$kind" -C "$work/$kind"
done
for tree in "$work"/{deb,rpm,pkg.tar.zst}/usr "$work/tar.gz/$stem"; do
    diff -qr "$stage" "$tree"
    cmp gui/pilvora.svg "$tree/share/icons/hicolor/scalable/apps/${desktop%.desktop}.svg"
    cmp LICENSE "$tree/share/doc/onedrive-fuse/LICENSE"
    for file in onedrive-download@ocdi.github.io/{extension.js,metadata.json}; do
        cmp "gui/gnome/$file" "$tree/share/gnome-shell/extensions/$file"
    done
    "$tree/bin/onedrive-fuse" --version
    "$tree/bin/onedrive-fuse-tray" --help >/dev/null
    desktop-file-validate "$tree/share/applications/$desktop"
done
(
    cd "$work"
    files=("$stem".{deb,rpm,pkg.tar.zst,tar.gz})
    sha256sum "${files[@]}" > "SHA256SUMS-$arch"
    mv "${files[@]}" "SHA256SUMS-$arch" "$out/"
)
echo "Built $stem packages in $out"
