# onedrive-fuse

[Project website](https://onedrive-fuse.ocdi.au/) · [Download](https://onedrive-fuse.ocdi.au/download) · [Support](https://onedrive-fuse.ocdi.au/support)

Mount OneDrive Personal, OneDrive for Business or a SharePoint Online
document library as a folder on Linux. Browse in your file manager, open
files in your usual apps and pin folders for offline use. The Rust FUSE
client downloads the parts of a file you read and caches them across mounts.
Revisit [cached folders](docs/cache.md#directory-refresh) while the client
checks for changes in the background. To browse and edit folders added
to **My files**, enable [shared folder shortcuts](docs/sharing.md).

**Experimental and read-only by default.** Try [writable mounts](docs/filesystem.md)
with disposable files first. In write-back mode, saves on your own drive
can finish locally before upload. Edits through shared shortcuts require
a connection and affect the owner's files. Check `onedrive-fuse status`
for pending uploads and recovery copies.

[Personal Vault is unsupported](https://github.com/ocdi/onedrive-fuse/issues/2).
Use [OneDrive on the web](https://onedrive.live.com/) to unlock it.

## Install

Choose a [release](https://github.com/ocdi/onedrive-fuse/releases) or
[Actions build](https://github.com/ocdi/onedrive-fuse/actions/workflows/build.yml)
for your architecture (`uname -m`). The `.deb`, `.rpm`, `.pkg.tar.zst` and
`.tar.gz` packages include the CLI, **OneDrive Activity** and the optional
[GNOME Files extension](docs/nautilus.md#enable-the-extension) for live
status emblems and right-click actions.
On Ubuntu, from a directory containing just the desired build:

```sh
sudo apt install ./onedrive-fuse-*-linux-"$(uname -m)".deb
```

You can also [build from source](docs/development.md) or
[try a local mount without a Microsoft account](docs/development.md#try-a-local-mount).
After upgrading, [update any installed login service](docs/profiles.md#upgrade-an-installed-service)
and choose **Quit tray** before reopening OneDrive Activity.

## Quick setup

1. Open [**OneDrive Activity → Add profile**](gui/README.md#set-up-a-profile).
   Check the empty mount folder and start with **Read only**. Choose whether
   to remember sign-in and mount at login.
2. For a subfolder, offline downloads, shared shortcuts or custom registration,
   expand **Advanced settings**. Otherwise keep the defaults for on-demand
   access to the whole drive.
3. Review the [privacy policy](https://onedrive-fuse.ocdi.au/privacy), choose
   **Sign in with Microsoft** and finish in your browser. Review your choices,
   select **Finish**, then **Open folder**.

For the terminal, run `onedrive-fuse setup` or `onedrive-fuse setup --advanced`.
If you skip login startup, run `onedrive-fuse mount` and follow the device-code
instructions. Close files and tabs before pressing Ctrl+C to unmount or
running `onedrive-fuse service stop` for a service.

Terminal setup uses the default profile. For a named profile, include its
name on every command, for example `onedrive-fuse --profile work status`.

## Guides

| I want to… | Read |
| --- | --- |
| Connect personal, work or SharePoint accounts | [Microsoft setup and permissions](docs/setup.md) |
| Understand what the client stores and sends | [Privacy policy](PRIVACY.md) |
| Inspect access, invite people or create a link | [Sharing](docs/sharing.md#inspect-and-add-access) |
| Browse and edit shared folders added to My files | [Shared shortcuts](docs/sharing.md#incoming-shortcuts) |
| Use the tray or monitor transfers | [OneDrive Activity](gui/README.md) |
| Check status, pin files, free space or resolve conflicts in GNOME Files | [Nautilus emblems and menu](docs/nautilus.md) |
| See availability and manage offline files in KDE Dolphin | [Dolphin overlays and menu](docs/dolphin.md) |
| Configure profiles, credentials and login startup | [Profiles and services](docs/profiles.md) |
| Pin files, work offline, switch folders or exclude build trees | [Caching and offline access](docs/cache.md) |
| Choose a write mode or understand moves and deletes | [Saving files and Linux behavior](docs/filesystem.md) |
| Investigate a failed mount, slow transfer or Nautilus error | [Diagnostics and logs](docs/diagnostics.md) |
| Check cached files against OneDrive | [Verify a file or folder](docs/recovery.md#verify-a-file-or-folder) |
| Retry an upload or rescue a conflicting edit | [Recover unsynced changes](docs/recovery.md) |
| Build, test or contribute | [Development](docs/development.md) · [Packaging](packaging/README.md) · [Roadmap](ROADMAP.md) · [Decisions](docs/adr/README.md) |

## License

onedrive-fuse is available under the [MIT License](LICENSE).
