# OneDrive Fuse v0.7.0 (beta)

You can now see what’s downloading, cancel a single transfer and choose how
much of a video to download before playback. This release also improves
how OneDrive Fuse handles saves when someone has a file locked online.

## Downloads and playback

- The optional progress window shows the oldest eligible full download
  after two seconds. Close the window to keep downloading or choose **Cancel** to stop
  that transfer. The app opening the file may report a read error.
- **Balanced**, the default for supported videos, normally downloads the
  whole video before playback. Choose **Conservative** to fetch parts as
  you watch or **Aggressive** to download even for thumbnails. Videos too
  large for the cache still load in parts. See the [video and cache guide](files-on-demand.md#videos).
- Ordinary pinned files can reopen from cache even on an offline mount.
- Small shared files need fewer requests. GNOME Files now marks fully
  cached shared files with a green check. After a remount, OneDrive Fuse
  verifies access and the file version online before reusing a shared
  file’s cached data. Subsequent reads during the same mount can reuse
  verified data without another permission check.
- Optional file type rules reduce unnecessary downloads of [camera sidecar
  files](nautilus.md#video-optimisation-rules).

## Saving and syncing

- In online write-back mode, a locked upload stays queued. OneDrive Fuse
  can retry after a metadata change if it verifies that the remote file
  and its contents still match. **Sync status** explains how unfinished
  edits can pause retries. Failed saves through shared folder shortcuts
  may require [manual recovery](sharing.md#recover-a-failed-save).
- Completed OnlyOffice DOCX saves can upload while the document stays open.
- If a folder deletion is blocked, the error explains where recycled files go.

## Desktop and sign-in

- The tray starts at login by default. Edit saved profiles in **Settings**
  and review changes before restarting a running mount.
- Switching Microsoft app registrations starts a fresh sign-in.
- This release also updates dependencies to address security advisories.

## Upgrading from v0.6.1

Save your work, let transfers finish and close open files on the mount.
Install the new package, restart **OneDrive Activity** and restart each
mount service. Choose **Update service…** if prompted. Both the mount and
tray need the update for download cancellation.

If you use GNOME Files, run `nautilus -q` and reopen Files to load the new
badges. This closes all Files windows.

[Download packages](https://github.com/ocdi/onedrive-fuse/releases)
