# Choosing a OneDrive client for Linux

Start with what should happen when you open your laptop without a connection.
Do you need every file in a working directory, or just a few folders from a much larger drive?

## Browse a large drive and keep selected files offline

**OneDrive Fuse** mounts your drive as a Linux folder. Apps can read part of a
large file without waiting for a full download. Pin a folder to keep complete
copies for offline use. The mount must be running to access them through that folder.
Try the [files on demand walkthrough](files-on-demand.md).

The client is experimental and starts read-only. Review [write modes](filesystem.md)
and [recovery](recovery.md) before editing important files. Personal Vault
requires OneDrive on the web.

## Keep a regular local directory in sync

Consider [abraunegg/onedrive](https://github.com/abraunegg/onedrive) if you want
to sync selected directories and keep using local files when the client exits.
Budget disk space for the files you choose to sync. For a commercial desktop
sync app, see [Insync](https://www.insynchq.com/).

## Use the same tools across cloud providers

[rclone](https://rclone.org/onedrive/) supports OneDrive and many other services.
It can also [mount a drive](https://rclone.org/commands/rclone_mount/) with
configurable caching. It's a good fit if you already use rclone for scripted
transfers or want one command-line tool for several providers.

## Trying more than one client?

Use separate, empty mount points outside any synced directories. Test with
disposable files and keep independent backups. A sync client can propagate
deletions to other devices.
