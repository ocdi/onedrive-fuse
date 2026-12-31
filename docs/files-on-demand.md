# OneDrive files on demand on Linux

Suppose your drive holds years of project files and you only need one folder
on a flight. Here's how to prepare it without downloading the whole drive.

## Open a file online

OneDrive Fuse includes a Microsoft application ID. If an older release
asks for one, see the [setup guide](setup.md).

1. [Install OneDrive Fuse](https://onedrive-fuse.ocdi.au/download). Open **OneDrive Activity → Add profile**. Choose an empty folder outside any existing sync folder and select **Read only**. Leave the full offline download option off.
2. Choose **Sign in with Microsoft** and finish in your browser. Return to the wizard, select **Finish → Open folder** and browse to a small test document.
3. Open it in your usual app. The client fetches the bytes the app reads. Some apps and previewers read the entire file.

<h2 id="videos">Play a video and check download progress</h2>

In **Configure profile… → Storage and startup → Video downloads**, choose
how to read [supported video files](cache.md#how-reads-use-the-cache) that aren’t pinned:

- **Balanced** (default) fetches parts for recognized thumbnailers. A player
  normally waits for the full video before playback starts.
- **Conservative** fetches parts as the player reads them. Seeking may take
  more requests.
- **Aggressive** requests the whole video even for thumbnails.

Videos too large for the cache use range reads. Reopening a video can reuse
the bytes still cached for that version. For shared files, the green
checkmark in GNOME Files means the file is fully cached. After a remount,
OneDrive Fuse checks access and the file version online before reusing
cached data. Reopening a file during the same mount can reuse verified
data without another permission check.

By default, OneDrive Activity shows one progress window for the oldest
eligible full download after two seconds. Downloads needed to save an
ordinary file skip the window. Opening a shared file for editing can still
trigger it. To disable the window, clear **Settings → General → Show
download progress after two seconds**.

Choose **×** to hide the window and keep downloading,
or **Cancel** to stop that download. Your player may report a read error.
The cloud file stays intact.

## Pin the folder before you travel

In [GNOME Files](nautilus.md) or [KDE Dolphin](dolphin.md) with the appropriate
extension, right-click the folder and choose **OneDrive → Always keep on this device**.
This downloads everything inside it, including subfolders. Check available
disk space first. Pins can exceed the normal cache limit.

![Dolphin showing the option to keep a file on this device](images/dolphin-online.png)

Open **Manage profiles → Sync status…** to check for unfinished downloads. A file you
opened earlier may only be partly cached. Wait for pinning to finish and check
for [pending updates](cache.md#pin-files-for-offline-use) before disconnecting.

![Dolphin showing the pinned file and Unpin action](images/dolphin-pinned.png)

## Test an offline start

Close your files and stop the online mount. Run
`onedrive-fuse --profile personal mount --offline`, replacing `personal`
with the name shown in **Manage profiles**. If you used the default terminal
profile, run `onedrive-fuse mount --offline` instead. Open the document again.
An explicit offline mount stays offline until you unmount it.

Close the document and press Ctrl+C in the terminal, then restart your
usual online mount. When you no longer need the offline copy, **Unpin**
allows the cache to reclaim space later. Deleting a file on a writable
mount can delete it from OneDrive.

See [cache management](cache.md) for terminal pinning and automatic reconnection.
