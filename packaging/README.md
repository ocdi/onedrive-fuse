# Linux packages

Each package contains `onedrive-fuse`, `onedrive-fuse-tray`, the **OneDrive
Activity** desktop launcher and documentation. The GUI locates the CLI next
to its own executable and monitors the user's `activity.sock`. Packages
never contain account settings, credentials or sockets. Installation
doesn't start a mount or enable a service. For a new installation, see the
[quick setup guide](../README.md#quick-setup). After an upgrade,
[refresh any installed user service](../docs/profiles.md#upgrade-an-installed-service).
Packaged guides are under `/usr/share/doc/onedrive-fuse/docs/`.
The [Nautilus extension](../docs/nautilus.md) is included under
`share/nautilus-python/extensions/`, with colored emblems under
`share/icons/hicolor/scalable/emblems/`. The Python loader is optional.

## GitHub Actions

**Actions → Build Linux packages → Run workflow** produces direct `.deb`
downloads and two bundles: `packages-x86_64` and `packages-aarch64`.
Each bundle contains a Debian package, RPM, Arch package, tar archive and
`SHA256SUMS-<architecture>`. Pushes to `main` and pull requests also build
the bundles. Untagged builds use a `-dev.<run>.<attempt>` suffix.

For branch protection, require **PR tests** from the **Test Linux** workflow.
It checks the client, GUI, Nautilus extension and updater on both x86_64 and
aarch64 for pull requests and merge queues. Package builds run separately
on pull requests and include the same tests on pushes and manual runs.

Both native Ubuntu 24.04 package runners unpack and compare all four formats
and install the `.deb` on the runner.
The normal tests use temporary profiles and sockets. Tests requiring a
kernel mount, keyring daemon or live Microsoft account are excluded.

Only **pushing a version tag** publishes a [GitHub release](https://github.com/ocdi/onedrive-fuse/releases).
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

The repository currently declares no license. Package metadata uses
`NOASSERTION` until the project owner specifies one.
