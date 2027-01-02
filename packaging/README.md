# Linux packages

Each package contains `pilvora`, `pilvora-tray`, the **Pilvora** desktop
launcher, its icon and documentation. The GUI locates the CLI next
to its own executable and monitors the user's `activity.sock`. Packages
never contain account settings, credentials or sockets. Installation
doesn't start a mount or enable a service. For a new installation, see the
[quick setup guide](../README.md#quick-setup). Services linked to
`/usr/bin/pilvora` pick up upgrades on their next start.
If you used an unnamed Pilvora v0.8 profile, follow the
[v0.8 upgrade steps](../docs/release-notes.md#upgrading-from-pilvora-v080)
before replacing the package. For OneDrive Fuse, follow the
[one-time migration steps](../docs/release-notes.md#moving-from-onedrive-fuse).
Packaged guides are under `/usr/share/doc/pilvora/docs/`.
All four formats include the [MIT License](../LICENSE) alongside the packaged
README at `share/doc/pilvora/LICENSE` under the installation prefix.
The [Nautilus extension](../docs/nautilus.md) is included under
`share/nautilus-python/extensions/`, with colored emblems under
`share/icons/hicolor/scalable/emblems/`. The Python loader is optional.

All formats include the optional [Pilvora Download Placement](../gui/README.md#position-the-download-window-on-gnome)
extension in `share/gnome-shell/extensions/pilvora-download@ocdi.github.io/`.
The extension supports GNOME Shell 45–51. Package installation leaves each
user's GNOME Shell settings unchanged. For an unpacked tar archive, first
copy the extension directory into
`${XDG_DATA_HOME:-$HOME/.local/share}/gnome-shell/extensions/`.
After signing out and back in, run `gnome-extensions enable pilvora-download@ocdi.github.io`
to place the popup below the top-right panel. Other desktops can use the
popup without GNOME Shell.

The optional [KDE Dolphin plugins](../docs/dolphin.md) are built separately.
For a distribution package, run `make -C dolphin` and then
`make -C dolphin install DESTDIR="$pkgdir"` on the target distribution.
Keep both native plugins, `pilvora-baloo` and the `pilvora-dolphin-*.svg` emblems together
in an architecture-specific `pilvora-dolphin` package. Depend on the
matching client, Qt 6 Widgets and DBus and KDE Frameworks 6 KIO, Config and CoreAddons runtime
libraries. Recommend Dolphin and the tray executable for conflict review.
The default packages and client build do not require KDE.

## GitHub Actions

**Actions → Build Linux packages → Run workflow** produces direct `.deb`
downloads and two bundles: `packages-x86_64` and `packages-aarch64`.
Each bundle contains a Debian package, RPM, Arch package, tar archive and
`SHA256SUMS-<architecture>`. Pushes to `main` and tags matching `v*` also build
the bundles. Untagged builds use a `-dev.<run>.<attempt>` suffix.

For branch protection, require **PR tests** from the **Test Linux** workflow.
Pull requests and merge queues run the client, GUI, Nautilus extension and
updater tests on x86_64 and aarch64 without building packages.

Package builds run the same tests first. Both native Ubuntu 24.04 runners
unpack and compare all four formats and install the `.deb` on the runner.
The normal tests use temporary profiles and sockets. Tests requiring a
kernel mount, keyring daemon or live Microsoft account are excluded.

Only **pushing a version tag** publishes a [GitHub release](https://github.com/ocdi/pilvora/releases).
Set the same base version in both Cargo manifests and update both lockfiles
before tagging. For example, with version `0.3.0`, use `v0.3.0` for a
release, `v0.3.0-rc.1` for a prerelease or `v0.3.0+ocdi.1` for a rebuild.
Publishing requires successful builds for both architectures. It uses the
workflow's built-in GitHub token and uploads eight packages and `SHA256SUMS`.
Verify a downloaded package with `sha256sum -c --ignore-missing SHA256SUMS`
in the download directory.

## Local build

Use the [client build requirements](../docs/development.md#build-the-client)
and the [GUI requirements](../gui/README.md), Python 3.11+, Bash, binutils,
`dpkg-deb`, `desktop-file-validate`, `bsdtar` and
[nFPM 2.48.0](https://github.com/goreleaser/nfpm/releases/tag/v2.48.0)
on `PATH`. On Ubuntu 24.04 the additional packages include
`libgtk-4-dev`, `desktop-file-utils` and `libarchive-tools`.

```sh
packaging/package.sh
cd dist/release
sha256sum -c "SHA256SUMS-$(uname -m)"
```

Build on the oldest compatible distribution you intend to support. The
script derives the minimum glibc version from both executables. The tar
archive has the same `bin/` and `share/` layout under a versioned directory;
it still requires the host's runtime libraries and `fusermount3`.
