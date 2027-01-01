# Saving files and Linux filesystem behavior

New profiles default to write-back. Existing profiles keep their access mode.
One-off mounts without a profile default to read-only.
Try writes with disposable files first. Avoid
editing the same file on another device during a save. The client checks
remote versions, but it cannot lock the remote item throughout a transfer.

## Choose a write mode

Set `mode` in your [profile](profiles.md#profile-settings) or override it
for one foreground mount:

| Mode | Command | When a save succeeds |
| --- | --- | --- |
| `read-only` | `pilvora mount --read-only` | Changes are disabled. |
| `write` | `pilvora mount --write` | `fsync` and close wait for synchronous uploads. |
| `write-back` | `pilvora mount --write --write-back` | `fsync` and close confirm a local save. Uploads run in the background. |

Both writable modes allow one writer per file. Opening an existing file
for editing generally needs a [full download](cache.md#how-reads-use-the-cache).
Nonempty uploads use a Graph session with sequential 3.125 MiB fragments.
Empty files use a single PUT. The client checks the remote version before
uploading and sends conditional headers. An empty PUT and its immediate
replays require the same eTag (`If-Match`). Write-back keeps the local edit.

If the eTag changes during a nonempty upload session, the final check can
still pass when the file ID, path and size are unchanged and both valid
content tags (`cTag`) match. Missing tags leave the original eTag check in force.

## Background uploads

**Upload pending · Locked online** means OneDrive refused an upload and the
local save is waiting for another attempt. Write-back retries after 10 seconds,
doubling the delay up to two minutes unless OneDrive asks for longer.
You can keep saving locally. If only the remote metadata changed, the client
can retry with the new eTag after verifying the same path, file ID, name,
content tag and size against the version checked before the lock. A different
remote file or content still requires review.

In write-back mode the client syncs the file and journal to local disk.
The new bytes are immediately visible through the mount. **Other devices
see them only after OneDrive accepts the upload.** Leave enough local space
for unsynced files and a working copy when editing an already queued file.

During an ordinary upload you can reopen the file for writing. The first
write uses a private copy, or an empty file for a full overwrite. A local
save can finish while the previous revision is still uploading. The next
upload uses the version OneDrive returns for that previous revision.
If the service stops before the reply, the latest saved contents remain
[pending](recovery.md#read-the-journal) for review. Lock retries and
resumed uploads can still delay a writer.

The activity history is for display. A power loss can leave recent entries
out of the history. The client uses the durable journal to recover pending
saves and decide which operations to retry.

ONLYOFFICE Desktop Editors on Linux can keep DOCX, XLSX and PPTX files
open without calling `fsync` on Ctrl+S. With a matching Office lock on this mount,
write-back recognizes a consecutive rewrite from byte zero followed by
`ftruncate` to the exact length. It verifies the ZIP entries, checksums,
ONLYOFFICE metadata and the main XML part for the file extension before
queuing the save. This check covers packages up to 32 MiB (64 MiB expanded).
Larger files, other formats and unrecognized saves still need the normal
application flush or close.
If `status` stays at `editing` or `queued`, save and close the document
and check again. A reader can see changes while writing is still in
progress. Sync Now cannot force an unfinished write to upload.

- `mkdir` records a new folder locally. You can browse it and copy a whole
  directory tree while OneDrive is still responding to the first request.
  Linux may need a listing of an **existing** destination directory first
  if its metadata is missing or stale. A visible duplicate gives “File exists”.
- Up to three workers per mount upload independent items in parallel.
  Creations sync parent first and deletions child first. Workers normally wait two seconds before
  creating a folder or uploading a file, so rapid saves can share an upload.
- After the first upload, repeated saves through the same open writer or
  under a LibreOffice lock created on this mount wait for 15 seconds of
  quiet. The timer stops extending after a minute. Closing the writer
  advances a delayed upload; removing the lock allows two seconds for Calc
  to recreate it during a save. Without a clear editing signal, the normal
  two-second delay applies. Only versions uploaded to OneDrive can appear
  in its history.
- The first LibreOffice lock and its final removal keep the normal two-second
  delay. When Calc replaces a synced lock during a save, repeated updates
  to that lock wait for 15 seconds of quiet, up to one minute. The existing
  lock stays visible online while the replacement waits.
- Run `pilvora sync-now` to skip save delays on a running online
  write-back mount. It returns immediately after scheduling. Check `status`
  for completion. LibreOffice lock files keep their separate timers.
  Network failures, server retry deadlines, missing parent
  folders and unfinished writes can still delay an upload. The separate
  `sync` command remains for unmounted recovery.
- If OneDrive refuses a file upload with **423 Locked**, close the online
  document. You can keep saving locally. Write-back retries after 10, 20,
  40 and 80 seconds, then every two minutes, allowing longer waits requested
  by the server. If the original online version changes, the client stops
  and reports a [conflict](recovery.md#review-file-conflicts).
- If an editor renames a new temporary file over a document before upload
  starts, the journal switches to the final name and keeps the document's
  original ID and eTag. Only the final contents need uploading. Removing
  a new file before upload cancels it.
  LibreOffice-style temporary names such as `lu12345678abc12.tmp` get
  15 seconds of quiet after creation or a save, up to one minute, to allow
  a slow save to finish the rename. Files left under those names still sync.
- `rmdir` cancels an empty queued folder locally. It returns “Device or
  resource busy” while the request is in flight. Wait for the folder and
  its contents to sync before renaming it.
- A closed, newly saved temporary file can replace a file in the same
  folder while an earlier save of the destination is uploading. The new
  contents are readable locally as soon as the rename succeeds. Existing
  readers keep their original copy. If several replacements arrive during
  the same upload, only the latest goes next, using the version returned
  by the first upload. If the service stops before that reply, the latest
  replacement remains [pending](recovery.md) under its final name.
- Other access to a file may wait for an upload already in progress on that file.
  Metadata refreshes, downloads and operations such as moving a directory
  can still wait on the network.

Run `pilvora status --watch` in another terminal. Look for
`0 unsynced file(s)` with no outstanding folders. A normal online shutdown
skips the delay and waits for queued uploads and deletes. Files waiting on online
locks resume on the next online write-back mount. Wait for the client to exit,
then check `pilvora status`. See [recovery after a failed upload or crash](recovery.md)
and [offline edits](cache.md#work-offline-and-reconnect).

## Rename and replace files

**Names that differ only in case.** You can rename `Hello.md` to `hello.md`.
If you rename a different note to `hello.md` while `Hello.md` exists in that
folder, Pilvora returns “File exists” before queuing the rename. This check
includes pending uploads and renames. A change on another device that
Pilvora hasn’t seen yet can still cause a sync conflict.

**Rename or move files.** On an online write-back mount, moving a
clean file to an unused name takes effect locally as soon as the client
records the move on disk. It reuses the cached listings for the batch.
An existing directory may need a refresh first. A new folder can receive
files before OneDrive has created it. The client prioritizes its parents
and performs the moves in the background.

You can read the file at its new location immediately. Within one folder,
Pilvora waits two seconds before sending a rename. If you keep typing a
note title, each rename before dispatch updates the queued destination.
Opening the file for writing, deleting it or reusing the old name advances
the timer and can wait for OneDrive. A rename already in flight must finish
before another one can proceed.

For moves between folders, wait for sync before editing, deleting, moving
again or reusing the old name. Other devices can still show the original.
Each remote move
checks the source path and eTag and asks OneDrive to fail on a duplicate.
An unexpected collision stays in [conflict review](recovery.md#review-file-conflicts).

Workers share a destination folder check for up to five seconds. They use
the recorded folder ID, so a new folder with the same name cannot take its
place. A refresh checks the path again, using the folder eTag when available.
Graph cannot check both eTags in the move request. If someone moves the
folder during that window, an in-flight file can follow it. The client
checks the returned parent ID and verifies the new path if the response
omits the ID or suggests the folder moved.

Folder moves and open writers can still wait for OneDrive. A synchronous move into a
new folder waits up to 30 seconds for creation. [Check both locations before
retrying](diagnostics.md#moving-into-a-new-folder).

**Move to an unused name.** For `notes.txt` → `ideas.txt`, Graph updates
the item by ID with an eTag check. A clean file can move without a download.
Open handles follow the move. Pending writes on the source must upload
successfully first. Close files inside a folder before moving it.

**Replace an existing file.** Some editors write `.notes.tmp`, then
rename it over `notes.txt`. If the temporary file has already reached
OneDrive, an online write-back mount records both versions and keeps a
complete copy of the temporary file. This may require a download first.
Once recorded, the new contents are visible locally. Readers already using
the old document keep their original copy.

With the temporary file closed for writing, the client uploads its contents
to the existing `notes.txt` in the background, verifies the result and
recycles `.notes.tmp`. This preserves the destination ID. Changes to either
version can stop sync for [conflict review](recovery.md#review-file-conflicts).
**Replacement on OneDrive is not atomic.** An error can leave both names present
with the new contents already saved. Check both before retrying.

Close writable handles on the destination first. An application requesting
`RENAME_NOREPLACE` gets an error on a known collision. The client cannot tell which
version an editor originally read when saving through a temporary file.
Directory replacement and rename exchange are unsupported.

## Remove files and folders

- By default, **Move to Trash** in Nautilus can move an item to a hidden `.Trash-<uid>`
  folder on the mount. OneDrive syncs that folder like any other, so the
  item still uses cloud storage. Restore it from Nautilus Trash with the
  same drive mounted. This action bypasses the OneDrive Recycle Bin.
- **Delete Permanently** in Nautilus and `rm` send a synced OneDrive file
  to the OneDrive Recycle Bin. On `--local` they remove the
  test file directly. An open reader retains access to the previous bytes
  after removal or replacement, which may require a full download.
- In **write-back** mode, deleting an ordinary synced file or locally empty
  folder hides it as soon as the delete is recorded on disk. Its name stays
  reserved until sync finishes. A cold folder can need a listing first.
  Open readers and outstanding edits can require a download or upload.
  `rm -rf` and recursive permanent deletion in Files remove children first.
  Workers wait for those deletes before trying their parent.
- LibreOffice recreates `.~lock.…#` files during saves. While a file deletion
  is still queued, write-back can replace it locally with an edit bound to
  the original lock's ID and version. If deletion is already in flight,
  creation waits up to 30 seconds for the worker and checks the name again.
  An unresolved deletion still keeps the name busy. Synced locks can warn other LibreOffice
  users, but sync delays mean they cannot guarantee exclusive access.
- If a file changed or someone added a child, the client cancels that delete
  and any queued parent deletes. Refresh Files to see the current contents.
  **Already recycled children stay in the OneDrive Recycle Bin.** Check
  `pilvora status` for [cancelled deletes](recovery.md#read-the-journal).
- For `rmdir`, the client checks folder identity, child count and raw
  children and explicitly requests a content tag (`cTag`). A folder eTag
  alone can stay unchanged when a file arrives. If OneDrive Personal omits
  the cTag and identifies the parent, Pilvora retries once by folder ID.
  The folder, parent and version must still match. On Personal, if the listing
  confirms the folder is empty and there is no usable cTag, Pilvora defaults
  to recycling with the folder eTag. A file added after the listing may go to
  the OneDrive Recycle Bin with the folder. Business and SharePoint, and
  [Personal profiles that require a cTag](profiles.md#profile-settings),
  keep the folder when no usable cTag is available.
- To deliberately recycle an entire tree, use **OneDrive → Recycle folder…**
  in [Nautilus](nautilus.md#right-click-menu). This separate confirmation
  includes unseen files and late arrivals. Ordinary `rmdir` still requires
  an empty listing, including when called by Nautilus.
- Unsynced edits block removal, replacement and moves of containing folders.
  See [pending folder recovery](recovery.md#resolve-a-folder-collision) if
  a directory has yet to sync.

### Skip GNOME Trash

On a writable mount, select **Skip Trash in GNOME Files** in **Configure profile…**,
set `no_trash = true` in the [profile](profiles.md#profile-settings), or
use `pilvora mount --no-trash` for one session. Use `mount --trash`
to override a saved preference. Read-only mounts are unaffected.

Nautilus offers **Delete Permanently…** and asks for confirmation. Its
warning refers to desktop recovery. Restore synced files from the OneDrive
or SharePoint recycle bin, subject to the service's retention policy.
**Deleting local-only files or cancelling new files before their first
upload is permanent.** A direct `gio trash` request fails without deleting
the file. Other file managers may use different checks.

If the mount root already contains your `.Trash-<uid>` directory, Nautilus
can keep using it. Restore anything you need from Trash first. To stop
using the directory, move it aside under another name or select the whole
directory and choose **OneDrive → Recycle folder…** in Files. Press Ctrl+H
to show hidden folders. Recycling moves the directory and its restore
records to the online bin. Enabling `no_trash` alone leaves it untouched.
When the name is free, an exact lookup sees an inaccessible virtual file
there. It never appears in listings or uploads. See [ADR 0009](adr/0009-gnome-trash.md).

## Linux metadata and interoperability

- **Space and quota:** `df` reports drive quota when available. Available
  bytes are capped by local staging space. Offline mounts report the local
  filesystem. Inode mappings last for the lifetime of the mount.
- **Links:** Graph's [driveItem](https://learn.microsoft.com/graph/api/resources/driveitem)
  has no portable POSIX symlink or hard-link type. The mount rejects link
  creation and never treats remote contents as link text. With
  [shared folders enabled](sharing.md), it generates relative links to
  read-only virtual folders. Arbitrary links remain unsupported, including
  in local-only trees.
- **Timestamps:** file moves and copies made by GNOME Files preserve the
  modification time. From a shell use `cp --preserve=timestamps`; plain `cp`
  normally sets a new time. For moves across filesystems, use `gio move`
  if your `mv` implementation omits timestamps (as uutils 0.12.0 does).
  Online write-back shows a timestamp-only change immediately and keeps
  the latest time per file in memory. The mount normally journals these
  changes within a second, or sooner on Sync Now or clean unmount. Until
  then, sync status may omit them and a crash can lose those times.
  Offline changes and saves containing file data still use the durable
  journal before returning. With background refresh enabled,
  a closed file can use the version in the last directory listing. Sync
  checks that version before applying the time so a remote replacement
  keeps its own timestamp. If a save is already queued, its
  staged file carries the time with the upload. Empty uploads can require
  a separate metadata update. A later write sets a new modification time.
  While OneDrive processes a timestamp update, further touches to the
  same version take effect locally. The mount keeps only the latest time
  in memory until the reply, so a crash during the request can lose it.
  If that time differs from the one sent, the mount journals one follow-up
  against the returned version. Renaming or deleting the file can still
  wait for the update.
  Use [Sync status or the journal](recovery.md#read-the-journal) to check
  for failed updates before switching devices.
  The mount uses [fileSystemInfo.lastModifiedDateTime](https://learn.microsoft.com/graph/api/resources/filesysteminfo)
  when available, falling back to the service time. OneDrive may round times
  or display the upload time on the web. Access and change times mirror the
  modification time. Remote directory timestamps cannot be set.
- **Permissions:** Graph controls sharing. The mount presents files as
  `0400` and directories as `0500`, adding owner write access on writable
  mounts. Changing owner, group or permissions is unsupported. `noexec`,
  `nodev` and `nosuid` remain enabled even for local-only trees. Use a
  native working directory for tools that need links or executable outputs.

[Roadmap](../ROADMAP.md) · [Back to the README](../README.md)
