# <img src="gui/pilvora.svg" width="56" alt=""> Pilvora — OneDrive and SharePoint for Linux

**Upgrading from OneDrive Fuse?** Read the [migration guide](docs/release-notes.md#moving-from-onedrive-fuse) before starting Pilvora. The package and commands have new names, and existing state must be moved manually.

[![Latest release](https://img.shields.io/github/v/release/ocdi/pilvora)](https://github.com/ocdi/pilvora/releases/latest)
[![Release downloads](https://img.shields.io/github/downloads/ocdi/pilvora/total)](https://github.com/ocdi/pilvora/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

[Project website](https://pilvora.ocdi.au/) · [Download](https://pilvora.ocdi.au/download) · [Support](https://pilvora.ocdi.au/support)

**Browse your drive without downloading it all.** Pilvora mounts OneDrive Personal,
OneDrive for Business or a SharePoint Online library as a Linux folder.
Open files in your usual apps and pin folders for offline use. This Rust
FUSE client fetches the parts your apps read and caches them across mounts.

| Online only | Pinned for offline use |
| --- | --- |
| ![Dolphin menu showing Always keep on this device](docs/images/dolphin-online.png) | ![Dolphin menu showing Pinned offline and Unpin](docs/images/dolphin-pinned.png) |

Shown in [KDE Dolphin](docs/dolphin.md) with separately built plugins.
The [GNOME Files extension](docs/nautilus.md) ships with the Linux packages.

**Pilvora is in beta.** New profiles default to [write-back](docs/filesystem.md).
Edits and deletions affect OneDrive. Keep independent backups and try
disposable files first. Saves on your own drive can finish locally before
upload. Edits through shared shortcuts require
a connection and affect the owner's files. Check `pilvora status`
for pending uploads and recovery copies.

[Personal Vault is unsupported](https://github.com/ocdi/pilvora/issues/2).
Use [OneDrive on the web](https://onedrive.live.com/) to unlock it.

## Install

If you used an unnamed Pilvora profile, follow the
[v0.8 upgrade steps](docs/release-notes.md#upgrading-from-pilvora-v080)
before replacing the package or updating a service.

Choose the [latest release](https://github.com/ocdi/pilvora/releases/latest)
for your architecture (`uname -m`). The `.deb`, `.rpm`, `.pkg.tar.zst` and
`.tar.gz` packages include the CLI, the **Pilvora** desktop app and the optional
[GNOME Files extension](docs/nautilus.md#enable-the-extension) for live
status emblems and right-click actions. Follow the
[package verification and installation instructions](https://pilvora.ocdi.au/download)
for Ubuntu, Debian, Fedora or Arch Linux. For development builds, use the
[Actions bundle](packaging/README.md#github-actions) and its
`SHA256SUMS-<architecture>` file instead of `SHA256SUMS`.

On Ubuntu, from a directory containing just the desired build:

```sh
sudo apt install ./pilvora-*-linux-"$(uname -m)".deb
```

You can also [build from source](docs/development.md) or
[try a local mount without a Microsoft account](docs/development.md#try-a-local-mount).
For named profiles, package upgrades take effect on the next service start.
[Update or restart the mount services](docs/profiles.md#upgrade-an-installed-service)
and choose **Quit tray** before reopening Pilvora.

## Quick setup

Starting with 0.6.0, Pilvora includes a public Microsoft application ID.
Most users can sign in without registering an app. If your organization requires
approval or an older release asks for a client ID, see [Microsoft setup](docs/setup.md).

1. Open [**Pilvora → Add profile**](gui/README.md#set-up-a-profile).
   Choose an empty folder outside other sync folders. Keep **Read and write ·
   background uploads** or choose **Read only** to browse without making changes.
   Choose whether to remember sign-in and mount at login.
2. For a subfolder, offline downloads, shared shortcuts or custom registration,
   expand **Advanced settings**. Otherwise keep the defaults for on-demand
   access to the whole drive.
3. Review the [privacy policy](https://pilvora.ocdi.au/privacy), choose
   **Sign in with Microsoft** and finish in your browser. Review your choices,
   select **Finish**, then **Open folder**.

For the terminal, run `pilvora setup` or `pilvora setup --advanced`.
If you skip login startup, run `pilvora mount` and follow the device-code
instructions. Close files and tabs before pressing Ctrl+C to unmount or
running `pilvora service stop` for a service.

Every profile has a name. The first one you save becomes the default.
Use **Set as default** in **Manage profiles** or run
`pilvora --profile work set-default`. To select a profile for one command,
run `pilvora --profile work status`.

## Guides

| I want to… | Read |
| --- | --- |
| Choose between a mount and a local sync folder | [Compare Linux clients](docs/compare.md) |
| See which Linux application workflows have been tested | [Application compatibility](docs/compatibility.md) |
| Reproduce the local filesystem baseline | [Benchmarks](benchmarks/README.md) |
| Try files on demand and prepare for a trip | [Offline walkthrough](docs/files-on-demand.md) |
| Connect a SharePoint document library | [SharePoint on Linux](docs/sharepoint-linux.md) |
| Connect personal, work or SharePoint accounts | [Microsoft setup and permissions](docs/setup.md) |
| Understand what the client stores and sends | [Privacy policy](PRIVACY.md) |
| Inspect access, invite people or create a link | [Sharing](docs/sharing.md#inspect-and-add-access) |
| Mount a shared folder link with optional immediate uploads | [Mount from a link](docs/sharing.md#mount-a-folder-from-a-link) |
| Browse and edit shared folders added to My files | [Shared shortcuts](docs/sharing.md#incoming-shortcuts) |
| Use the tray or monitor transfers | [Tray and Sync status](gui/README.md) |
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

Pilvora is available under the [MIT License](LICENSE).
