# Documentation

## Getting started

- [Compare OneDrive clients for Linux](/compare)
- [Check application compatibility and avoid spreadsheet conflicts](/compatibility)
- [Filesystem benchmarks](/benchmarks)
- [Try files on demand and test offline access](/files-on-demand)
- [Mount a SharePoint Online document library](/sharepoint-linux)

## Check transfers and conflicts

Open **Pilvora** to see **Manage profiles**. Choose **Sync status…** for a profile or click the tray cloud. **All activity** shows pending work and partial reads. Choose **Completed** for finished transfers.

## Connect a drive

1. [Install Pilvora](/download) and open **Pilvora → Add profile**.
2. Choose an empty folder outside other sync folders. Select **Read only** to browse without changing cloud files.
3. Choose **Sign in with Microsoft** and finish in your browser. Return to the wizard, review the profile and select **Finish → Open folder**.

Pilvora includes a public application ID. If your organization requires its own ID, enter it under **Advanced settings** before signing in. See [Microsoft permissions and registration](docs/setup.md) for approval requirements and older versions.

For terminal setup, run `pilvora setup`.

See the [desktop walkthrough](https://github.com/ocdi/pilvora/blob/main/gui/README.md) or [profiles and startup guide](docs/profiles.md) for multiple accounts and mounting at login.

## Work with files

- [Edit a saved profile and review changes](docs/profiles.md#profile-settings)
- [Track or cancel a download and choose how videos load](/files-on-demand#videos)
- [Reduce camera sidecar downloads with optional file type rules](docs/nautilus.md#video-optimisation-rules)
- [Enable status icons and right-click actions in GNOME Files](docs/nautilus.md)
- [Build and enable the optional KDE Dolphin plugins](docs/dolphin.md)
- [Limit background downloads from desktop search](docs/profiles.md#background-search-indexing)
- [Use OneDrive thumbnails in GNOME Files and Dolphin](docs/nautilus.md#experimental-onedrive-thumbnails)
- [Pin files, work offline and manage disk space](docs/cache.md)
- [Choose how writes, moves and deletes work](docs/filesystem.md)
- [Share files and manage access](docs/sharing.md)
- [Check your uploads and recover unsynced changes](docs/recovery.md)

## Contribute

[Build and test locally](docs/development.md), explore the [design decisions](docs/adr/README.md) or view the [source code](https://github.com/ocdi/pilvora).
