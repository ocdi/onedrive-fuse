# Documentation

## Getting started

- [Compare OneDrive clients for Linux](/compare)
- [Try files on demand and test offline access](/files-on-demand)
- [Mount a SharePoint Online document library](/sharepoint-linux)

## Connect a drive

1. [Install OneDrive Fuse](/download).
2. [Check Microsoft permissions and registration options](docs/setup.md). Use your organization's application ID if required.
3. Open **OneDrive Activity → Add profile**, choose an empty local folder outside other sync folders and follow the sign-in prompts. For terminal setup, run `onedrive-fuse setup`.

See the [desktop walkthrough](https://github.com/ocdi/onedrive-fuse/blob/main/gui/README.md) or [profiles and startup guide](docs/profiles.md) for multiple accounts and mounting at login.

## Work with files

- [Enable status icons and right-click actions in GNOME Files](docs/nautilus.md)
- [Build and enable the optional KDE Dolphin plugins](docs/dolphin.md)
- [Pin files, work offline and manage disk space](docs/cache.md)
- [Choose how writes, moves and deletes work](docs/filesystem.md)
- [Share files and manage access](docs/sharing.md)
- [Check your uploads and recover unsynced changes](docs/recovery.md)

## Contribute

[Build and test locally](docs/development.md), explore the [design decisions](docs/adr/README.md) or view the [source code](https://github.com/ocdi/onedrive-fuse).
