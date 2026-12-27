# Download OneDrive Fuse

Choose a Linux package from the [latest GitHub release](https://github.com/ocdi/onedrive-fuse/releases/latest).
Each includes the command-line client, OneDrive Activity and the optional GNOME Files extension.

## Choose your package

Run `uname -m` in a terminal to check whether you need `x86_64` or `aarch64`.

- **Ubuntu or Debian:** download the `.deb` file.
- **Fedora:** download the `.rpm` file.
- **Arch Linux:** download the `.pkg.tar.zst` file.
- **Other distributions:** see the [tar archive instructions](https://github.com/ocdi/onedrive-fuse/blob/main/packaging/README.md) or [build from source](docs/development.md).

Download `SHA256SUMS` to the same directory and run `sha256sum -c --ignore-missing SHA256SUMS`. Check that your package reports `OK` before installing it.

## First mount

Install the package with your distribution's package manager. Open **OneDrive Activity → Add profile** or run `onedrive-fuse setup`. [Follow the setup guide](/docs) for sign-in and older versions.

OneDrive Fuse is experimental. Start read-only and try writable mounts with disposable files first. Review the [privacy policy](/privacy) before signing in.

Upgrading? [Update your login service](docs/profiles.md#upgrade-an-installed-service) and restart OneDrive Activity.
