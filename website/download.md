# Download Pilvora

Pilvora was previously called OneDrive Fuse. The package and command remain `onedrive-fuse`. Older releases list the launcher as **OneDrive Activity**. Your profiles and settings carry over.

Choose a Linux package from the [latest GitHub release](https://github.com/ocdi/onedrive-fuse/releases/latest).
Each includes the command-line client, the Pilvora desktop app and the optional GNOME Files extension.
Already installed? [Check the upgrade steps](#upgrade) before replacing the package.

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

<h2 id="upgrade">Upgrade an existing installation</h2>

1. Let transfers finish, save your work and close files and tabs on the mount.
2. Install the new package and restart **Pilvora**. Choose **Update service…** if offered for a profile, or [restart its mount service](docs/profiles.md#upgrade-an-installed-service). Both the tray and the mount need the update to show download controls.
3. **Using GNOME Files?** Run `nautilus -q` and reopen Files. This closes all Files windows and loads the updated extension. Until you restart Files, a fully downloaded shared file may still show **Online only**.

**Using GNOME download placement?** Version 1 only recognises the old window title. If you installed a per-user copy, refresh it with `./update.sh --gnome-only` from the updated checkout or recopy the extension from the new tar archive. Sign out and back in to load the new version.

If you installed the launcher manually, [refresh the launcher and icon](https://github.com/ocdi/onedrive-fuse/blob/main/gui/README.md#optional-desktop-launcher) to see Pilvora in your app menu.

## First mount

Pilvora includes a Microsoft application ID. Most users can sign in directly without registering an app or copying an ID.

Open **Pilvora → Add profile** or run `onedrive-fuse setup`. Follow the [setup guide](/docs) or [connect a SharePoint library](/sharepoint-linux).

Pilvora is in beta. New profiles default to write-back: saves upload in the background and deletions affect OneDrive. Try disposable files first or choose **Read only** to browse without making changes. Review the [privacy policy](/privacy) before signing in.

If an older release asks for a client ID, use the [public ID in the Microsoft setup guide](docs/setup.md) or the ID supplied by your organization.
