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

## Install on Linux

Open a terminal in a folder containing only the verified package and `SHA256SUMS`.
Run the command for your distribution:

- **Ubuntu or Debian:** `sudo apt install ./onedrive-fuse-*-linux-"$(uname -m)".deb`
- **Fedora:** `sudo dnf install ./onedrive-fuse-*-linux-"$(uname -m)".rpm`
- **Arch Linux:** `sudo pacman -U ./onedrive-fuse-*-linux-"$(uname -m)".pkg.tar.zst`

For status icons and right-click actions, [enable the GNOME Files extension](docs/nautilus.md#enable-the-extension).
The optional [KDE Dolphin plugins](docs/dolphin.md) require a separate build from source.

## First mount

**OneDrive Fuse 0.6.0 includes a Microsoft application ID.** Most users can sign in directly without registering an app or copying an ID.

Open **OneDrive Activity → Add profile** or run `onedrive-fuse setup`. Follow the [setup guide](/docs) or [connect a SharePoint library](/sharepoint-linux).

OneDrive Fuse is in beta. New profiles default to write-back: saves upload in the background and deletions affect OneDrive. Try disposable files first or choose **Read only** to browse without making changes. Review the [privacy policy](/privacy) before signing in.

If an older release asks for a client ID, use the [public ID in the Microsoft setup guide](docs/setup.md) or the ID supplied by your organization.

Upgrading? [Update your login service](docs/profiles.md#upgrade-an-installed-service) and restart OneDrive Activity.
