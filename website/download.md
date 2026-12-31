# Download Pilvora

**Upgrading from OneDrive Fuse?** [Move your state before starting Pilvora](/release-notes). Version 0.8 changes package names, settings, login services and desktop extensions.

Choose a Linux package from the [latest GitHub release](https://github.com/ocdi/pilvora/releases/latest).
Each includes the command-line client, the Pilvora desktop app and the optional GNOME Files extension.
Already installed? [Check the upgrade steps](#upgrade) before replacing the package.

## Choose your package

Run `uname -m` in a terminal to check whether you need `x86_64` or `aarch64`.

- **Ubuntu or Debian:** download the `.deb` file.
- **Fedora:** download the `.rpm` file.
- **Arch Linux:** download the `.pkg.tar.zst` file.
- **Other distributions:** see the [tar archive instructions](https://github.com/ocdi/pilvora/blob/main/packaging/README.md) or [build from source](docs/development.md).

Download `SHA256SUMS` to the same directory and run `sha256sum -c --ignore-missing SHA256SUMS`. Check that your package reports `OK` before installing it.

## Install on Linux

Open a terminal in a folder containing only the verified package and `SHA256SUMS`.
Run the command for your distribution:

- **Ubuntu or Debian:** `sudo apt install ./pilvora-*-linux-"$(uname -m)".deb`
- **Fedora:** `sudo dnf install ./pilvora-*-linux-"$(uname -m)".rpm`
- **Arch Linux:** `sudo pacman -U ./pilvora-*-linux-"$(uname -m)".pkg.tar.zst`

For status icons and right-click actions, [enable the GNOME Files extension](docs/nautilus.md#enable-the-extension).
The optional [KDE Dolphin plugins](docs/dolphin.md) require a separate build from source.

<h2 id="upgrade">Upgrade an existing installation</h2>

For `onedrive-fuse` packages, follow the [one-time migration steps](/release-notes) first. If the latest release still lists only `onedrive-fuse` files, use the [v0.7 instructions](https://github.com/ocdi/pilvora/blob/v0.7.0/README.md) until v0.8 is published.

For an existing `pilvora` installation, finish transfers and close open files. Install the new package, restart the tray and [restart each mount service](docs/profiles.md#upgrade-an-installed-service). Run `nautilus -q` to close all GNOME Files windows and reopen Files to load the updated extension.

## First mount

Pilvora includes a Microsoft application ID. Most users can sign in directly without registering an app or copying an ID.

Open **Pilvora → Add profile** or run `pilvora setup`. Follow the [setup guide](/docs) or [connect a SharePoint library](/sharepoint-linux).

Pilvora is in beta. New profiles default to write-back: saves upload in the background and deletions affect OneDrive. Try disposable files first or choose **Read only** to browse without making changes. Review the [privacy policy](/privacy) before signing in.

If an older release asks for a client ID, use the [public ID in the Microsoft setup guide](docs/setup.md) or the ID supplied by your organization.
