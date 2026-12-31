# Choosing a OneDrive client for Linux

If your drive is larger than your laptop's disk, a mount lets you browse it
on demand. If you need your files even when the client is closed, choose
a local sync folder.

## Linux client comparison

| Client | How files arrive | What you can use offline | After the client stops |
| --- | --- | --- | --- |
| **OneDrive Fuse** | Reads parts of files on demand | Pin whole folders. New profiles use write-back by default online. | Remount offline to use the cache. Offline edits require explicit write access. |
| [onedriver](https://github.com/jstaf/onedriver) | Downloads files on demand | Read previously opened files when the connection drops | Remount to use the cache |
| [rclone mount](https://rclone.org/commands/rclone_mount/) | Streams data or caches ranges with `--vfs-cache-mode full` | For a complete offline folder, use [rclone copy](https://rclone.org/commands/rclone_copy/) before leaving | Local copies remain; the mount closes |
| [abraunegg/onedrive](https://github.com/abraunegg/onedrive) | Syncs files selected by filters | Read and edit synced files locally | Synced files remain |
| [Insync](https://www.insynchq.com/onedrive) | Selective sync through a desktop app | Read and edit locally synced files | Synced files remain |

## OneDrive Fuse on the desktop

| Task | What happens | What to check |
| --- | --- | --- |
| Connect an account | The setup wizard uses a built-in Microsoft application ID. Choose **Sign in with Microsoft** and finish in your browser. | No app registration is needed for most users. Your organization may require [approval or its own application ID](setup.md). |
| Preview a photo library | GNOME Files and Dolphin can use [cloud thumbnails](nautilus.md#experimental-onedrive-thumbnails) instead of reading each original. | Look for **OneDrive thumbnails in Files and Dolphin** in **Storage and startup**. It's experimental and off by default. Missing previews can still trigger downloads. |
| Limit background downloads | New profiles exclude the whole drive from GNOME LocalSearch and KDE Baloo by default. [Search indexing controls](profiles.md#background-search-indexing) also let you exclude selected folders. | KDE requires the optional Dolphin helper. Excluded files may be missing from desktop search. Existing profiles keep their settings. |
| Browse nested folders | Cached listings survive remounts. [Directory prefetch](cache.md#directory-refresh) loads nearby folder names without downloading file contents. | Prefetch requires delta tracking. Cached listings can briefly be out of date. |
| Play a video | By default, playback requests a full download when the video fits in the cache. OneDrive Activity lets you cancel long downloads. | Choose [Conservative](cache.md#how-reads-use-the-cache) for range reads. Seeking can require more requests. |
| Adjust a saved profile | [Configure profile…](profiles.md#profile-settings) lets you review changes before restarting a mount. | For some storage changes, choose **Save for next mount** to keep working. |
| Take a folder offline | Right-click to pin the folder and its contents. | Enable the [GNOME Files extension](nautilus.md) or build the [Dolphin plugins](dolphin.md) separately. |
| Lose your connection while editing | An online [write-back mount](cache.md#connection-lost-during-write-back) can resume queued uploads when the connection returns. | Check `onedrive-fuse status` for conflicts. Shared shortcuts require a connection for edits. |
| Save repeatedly in LibreOffice | [Write-back](filesystem.md) can batch quick saves into one upload. | Run `onedrive-fuse sync-now` to request an earlier upload. Check completion before switching devices. |
| Review version history | Earlier versions remained available after saving in a [manual test](https://github.com/ocdi/onedrive-fuse/issues/35). | Check OneDrive on the web after upload. The test covered one workflow; the editor and mount mode weren't recorded. |
| Check local files | [Verify a file or folder](recovery.md#verify-a-file-or-folder) against OneDrive and [review conflicts](recovery.md#review-file-conflicts) in OneDrive Activity. | Choose **Keep both** to preserve competing edits. |
| Share from GNOME Files | [Inspect access](sharing.md), invite people or create a sharing link. | Invites and new links require a writable mount. |

Using v0.5.0? If setup asks for a client ID, copy the [public ID](setup.md).
See the [release notes](https://github.com/ocdi/onedrive-fuse/releases) for changes since your build.

## Browse a large drive and keep selected files offline

**OneDrive Fuse** mounts your drive as a Linux folder. Many apps can read just
part of a file. Video playback can wait for a full download. Pin a folder to keep complete
copies for offline use. The mount must be running to access them through that folder.
Try the [files on demand walkthrough](files-on-demand.md).

Choose **Read only** to explore safely. Review [write modes](filesystem.md)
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
