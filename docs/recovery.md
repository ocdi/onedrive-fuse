# Recover unsynced changes

**Keep the profile's state directory.** Unsynced files take precedence over
the cloud version in the mount and are protected from eviction. A failed
upload can block further writes. Some applications ignore errors on close.

1. Check `pilvora status` while the mount is running. If uploads are
   active, follow them with `pilvora status --watch`.
2. For a [file conflict](#review-file-conflicts), review the versions
   while mounted. For `sync`, `rescue` or
   `cancel-move`, leave mounted directories and stop the mount. Use
   `pilvora service stop` for a service or Ctrl+C for a foreground
   mount. Wait for the client to exit, then check `status` again.
3. Use the **same profile, state directory and mounted folder** throughout
   recovery. The examples use a default profile with saved settings. For a
   named profile, use e.g. `pilvora --profile work status` and include
   `--profile work` on every command. Repeat any custom `--state` option.

If **Sync status** shows **Reconnecting**, keep the online write-back mount running.
It [resumes queued saves](cache.md#connection-lost-during-write-back) when
the connection returns. Check `status` again for conflicts or uncertain
operations requiring review.

After waking from sleep, leave the client running while it reconnects and
renews an expired sign-in. If someone else edited the file, [review the
conflict](#review-file-conflicts). If OneDrive denies access to the file or
refuses the upload, the save can remain `pending` even when the drive is
online. Stop the mount and [rescue the local copy](#rescue-a-file) if you
need it immediately. Otherwise, restore access and compare the online copy
before running `sync` with the mount stopped.

**Before downgrading**, use the current version to sync outstanding changes
or [rescue unsynced files](#rescue-a-file). Stop the mount and check
`pilvora status` to confirm the queue is empty before letting an older
version use the same state directory. If a folder was replaced at the same
path, an older version may upload queued files into the replacement folder
without detecting the change.

## Verify a file or folder

```sh
pilvora verify /Documents
pilvora --profile work verify /Documents/report.pdf --details
```

Use the same profile, drive and folder as the last mount. The path is
relative to that folder. The command works mounted or unmounted and needs
an online connection. It requests read access, can reuse a saved sign-in,
and keeps renewed tokens in memory. It does not sync, rescue, repair,
download file contents or change cache eviction priority.
SQLite can update shared-memory reader marks while a mount is running.
If the mount overrode the profile mode, use `--remember --credential-slot write`
for a saved `--write` login or `--remember --credential-slot read` for `--read-only`.
Use `--verbose` for diagnostics on stderr; verification rejects `--log-file`.

Folders are recursive. Start small: `verify /` lists the entire selected
tree, one folder at a time, and can read every complete cached file from
disk. The report shows counts and paths needing attention; `--details`
includes the other paths too. Treat the output as private.
Long scans print counts to standard error. If a stopped cache still has
a SQLite write-ahead log, verification reads the index and log through a
private temporary copy under `/var/tmp`, ignoring `TMPDIR` to avoid
syncing the index. Allow space there for those two files. Ctrl+C
and normal termination wait for cleanup; a forced kill or system crash can
leave that private copy behind.

| Result | Meaning and next step |
| --- | --- |
| Content verified | The cached copy matches the listed ID, version, size and supported checksums. |
| Metadata only | ID, version and size match. No supported checksum was listed, so same-size corruption could go undetected. This includes the local test backend. |
| Online only / Ranges only | No full cached copy was checked. Preview ranges are never certified as complete. Pin the file if you need it offline. |
| Missing pinned copy / Incomplete pin | Check **Sync status** and retry **Always keep on this device**. |
| Pending edits / Conflicts / Journal | Check `status` and the [journal guide](#read-the-journal). Unsynced edits are never treated as clean copies. |
| Version changed / Not listed online | Check OneDrive for a rename, replacement, deletion or change in access. Absence from a listing does not prove deletion. |
| Copy unavailable / Size/checksum mismatch | Keep the cache and protect any edits. Check local storage and compare a separate copy from OneDrive before replacing anything. |

For a complete, clean cached file, `--details` distinguishes a different item
ID from an eTag change on the same item. In the latter case it compares
the local size and any supported checksums from the online listing without
downloading the file. Even a checksum match leaves the cached version
unchanged and reports **Version changed**.

The command exits nonzero for attention items or an incomplete scan. An
exit status of zero can include metadata-only, online-only and range entries.
Pending deletions require attention. Cancelled deletion notices remain in
`status` for up to 24 hours and do not affect verification.
This checks ordinary files on the selected drive; it skips incoming shortcuts,
local-only contents and separate shared working copies. It does not cover
unsaved application buffers. Online listings reflect each request's time,
not an atomic snapshot. For previews, verification compares the set of
file versions only. Adding or evicting ranges of the same version can go
undetected. If verification reports a cache change or a listing fails,
retry after activity settles or the service's requested wait.

## Transfer verification

For full downloads and uploads, the client checks the byte count and compares
SHA-1 and QuickXorHash checksums when supplied by Graph. QuickXorHash is
checked on 64-bit builds. Upload verification can require an extra local read
of the entire file, including after resuming a session. Without a supported
checksum, size and version checks cannot detect same-size corruption. Partial
reads use range and version checks only.

An upload may already be online when verification fails or the mount stops
before recording success. Keep the local copy. Check the online file before
retrying. If `sync` finds the name taken or the version changed, it preserves
the local edit for conflict review, even if both copies look identical.

If a chunk response is lost, the client asks the upload session which
bytes it accepted before sending more. A missing session does not prove
whether the last chunk committed. If the journal shows `pending`, check
the online file and stop the mount before choosing how to recover.
For an existing file, `sync` checks the original item ID and version again.
An unchanged destination allows a fresh upload; a changed one stops for
conflict review. To compare copies manually instead, [rescue the file](#rescue-a-file).
Rescue removes the edit from the queue, so keep the rescued file and
copy it back manually if needed.

## Read the journal

| State | Meaning and next step |
| --- | --- |
| `editing` | A writable handle is open. Close the application and recheck. |
| `queued` | Saved locally. Let write-back finish or [retry online](#retry-online). |
| `locked` | OneDrive refused the upload because the file was locked. Close the document in Office or on other devices. Online write-back retries automatically. Otherwise [retry online](#retry-online). |
| `pending` | An upload is in progress, failed or has an uncertain outcome. Once stopped, check the remote file and use `sync` to recheck its version. |
| `conflict` | The remote version changed or the name is taken. [Review the versions](#review-file-conflicts) or [rescue the local copy](#rescue-a-file). |
| `timestamp-queued` | The local modification time is waiting to sync. Sync Now can advance the update. |
| `timestamp-pending` / `timestamp-conflict` | The time update failed or the online version changed. Check the online file. After unmounting, run `pilvora sync` to retry against the original version or `pilvora cancel-time /path` to forget only the local timestamp request. Cancellation leaves file contents untouched and cannot undo a completed online update. |
| `move-queued` / `move-moving` | The file is visible at its destination. OneDrive is still processing the move. |
| `move-pending` | Check both locations, then run `sync` while unmounted. The client checks the item's ID at the destination before retrying. |
| `move-conflict` | The source, destination or parent has changed. [Review the conflict](#review-file-conflicts). |
| `interrupted` | An edit failed or the mount stopped during a write. Rescue and inspect the possibly partial file. |
| `folder-queued` / `folder-creating` | A new directory is waiting or being created. Children wait for their parent. |
| `folder-pending` | Creation failed or the outcome is uncertain. Retry online. |
| `folder-conflict` | A remote item blocks this branch. [Resolve the folder collision](#resolve-a-folder-collision). |
| `delete-file-queued` / `delete-folder-queued` | Hidden locally. The next online write-back mount or `sync` processes the delete after its children. |
| `delete-file-deleting` / `delete-folder-deleting` | A worker is verifying or recycling the item. Wait for the result. |
| `delete-folder-recycling` | The confirmed Nautilus action is recycling the entire online folder. An interrupted request is never replayed automatically. |
| `delete-cancelled` | No automatic retry. Inspect the online item and Recycle Bin, especially after a lost response or crash. The current contents appear on refresh. |

Cancelled deletes are recent notices, excluded from the unsynced count.
`status` shows up to 100 from the last day. Retrying a delete clears its
previous notice. Already recycled children must be restored separately.

## Review file conflicts

Use an **online write-back mount** with the current client.
Click the notification or open **Sync status** for the affected
profile in **Manage profiles**. Choose **Resolve…** beside a file at the
top of **All activity**, or **Review all…** for multiple conflicts.
Review shows the size and last-modified time of your incoming copy and
the current OneDrive version in your local time zone.

If a new file's original folder disappeared or was replaced before upload,
**Sync status** shows the saved file's path even if the folder is gone
from the mount. The client keeps the local edit and won't upload it to a
different folder with the same name. Stop the mount and [rescue the file](#rescue-a-file)
to a new location outside the mount. Older conflicts may lack the folder
diagnosis; check `pilvora status` for the saved path.

In [Nautilus](nautilus.md#right-click-menu), right-click a file or folder
marked **Conflict** and choose **OneDrive → Resolve conflicts…**. This
limits the review to that selection, including conflicts below selected
folders. A move may appear through its source or destination folder.
Starting another review on the same mount replaces the previous tickets;
reopen the review if your choices are reported as skipped.

- **Keep both** uses a free name such as `notes (2).txt`. The original
  destination stays untouched. A new collision stops the operation again.
- **Overwrite local** downloads the displayed OneDrive version and
  **permanently discards your unsynced local edit**. OneDrive stays
  unchanged. This option requires a file conflict with an online file
  at the same path. It is unavailable for moves and missing targets.
  If the file is open, either version changes, or the download fails,
  the client keeps the conflict. Choose **Keep both** if you need the edit.
- **Overwrite online** replaces the displayed OneDrive version. A completed
  local save can stay open in your editor for this choice. Close the file
  for moves, incomplete saves or other resolution choices. Check the paths
  in the confirmation. If someone changes the target before the version
  check, the client retains the conflict. For a move, Graph may need to
  upload the cached copy and recycle the source in separate steps.
  [Replacement is not atomic](filesystem.md#rename-and-replace-files).
- **Apply to all** covers the remaining files in this review for this
  profile. Both overwrite options ask for confirmation and list the
  affected paths. Each file is checked separately. Later conflicts always
  need a new choice.
- **Skip this file** leaves it unresolved and shows the next conflict.
- **Close review** leaves unresolved edits saved locally and unsynced.
  It keeps earlier decisions and schedules no reminder. Reopen the review
  from Files or **Sync status** when you’re ready.

The terminal equivalent handles one file at a time **without a confirmation
prompt**. Use the **destination** path for a move. Choose one command, then
check `status`:

```sh
pilvora resolve '/Projects/notes.txt' --keep-both
# Or, to discard the local edit and use the OneDrive version:
pilvora resolve '/Projects/notes.txt' --overwrite-local
# Or, to replace the OneDrive version (also accepts --overwrite):
pilvora resolve '/Projects/notes.txt' --overwrite-online
```

**Overwrite local** waits for a [verified download](adr/0008-overwrite-local.md).
The other choices queue an upload or move for background sync. On an unexpected
move collision, it tries to cache a complete copy of the original version.
If the source has already changed or cannot be downloaded, the journal
and any previously cached data stay protected. A complete copy is required
for a move overwrite. A changed source or replaced parent, interrupted
edit or folder collision requires manual recovery.

For manual recovery, check both remote paths in OneDrive. With the mount
stopped, [rescue](#rescue-a-file) a fully cached `move-conflict` using its
destination path. If the copies you need are already safe elsewhere, use
`pilvora cancel-move '/Projects/notes.txt'` to discard the local
move request. This releases its cached data for eviction and refreshes both
directories on the next online mount. It never undoes a completed server move.

## Retry online

With the mount stopped and connectivity restored:

```sh
pilvora sync
pilvora status
```

`sync` requests write access. It checks pending folders parent first, then
reconciles moves and retries `queued`, `locked` and `pending` files. A clean result shows `0 unsynced file(s)`
and no outstanding folders. If you mounted with one-off options, repeat
the original tenant, drive ID and folder as applicable, for example
`pilvora sync --folder /FuseTest`. For the [local demo](development.md#try-a-local-mount),
use `pilvora --state "$demo/state" sync --local "$demo/remote"`.

After a crash, an online `--write --write-back` remount also resumes
queued saves, locked files and queued moves and reconciles interrupted
folder creations. With remembered sign-in, it checks interrupted multipart
uploads in the background. If the saved session still matches the local
file and destination, it continues at the offset OneDrive confirms.
The server must report one continuous missing range through the end of the
file. If it reports gaps, the client keeps the local copy pending.

For a new file, an empty entry at the destination may appear during the
upload. The client can continue the original exclusive session but never
replaces the empty file on the strength of its size alone. A name collision
or changed destination leaves the local copy available for conflict review.

If the session is missing or expired, the mount won't start a new upload
for an uncertain save. If the file stays `pending`, check the online copy,
stop the mount and run `sync` as above.

After upgrading, a queued new file in a subfolder may lack a recorded
folder ID. The mount leaves it `pending` to avoid uploading into a replaced
folder. Confirm the destination and its sharing permissions online before
running `sync` while unmounted. If the folder changed, use `rescue` first.

Older clients left locked uploads as `pending`. After closing the document
online, run `sync` once while unmounted. This checks the original version
and records `locked` if the server still refuses the upload. The next
online write-back mount will [retry the lock](filesystem.md#background-uploads).

Graph reads retry transient failures up to three times. Throttled requests
honor `Retry-After`; waits over 30 seconds are left for a later attempt.
After a lost chunk response the client checks the upload session before
resending. With remembered sign-in, Secret Service also stores session
URLs for uploads larger than one chunk. `sync --remember` can resume a
valid session if the local bytes and remote version are unchanged. Explicit
`sync` can restart an expired session after checking the destination.
`logout` removes the saved session URLs.

## Rescue a file

Use `rescue` with the mount stopped to **take a file out of the queue**.
Use the path shown by `status`, relative to the mounted folder. For example,
if the mount shows `~/OneDriveMount/notes.txt`, the first argument is
`/notes.txt`. Choose a new destination outside the mount and state directory.

```sh
pilvora rescue /notes.txt "$HOME/notes-recovered.txt"
pilvora status
```

`rescue` copies the local bytes to the destination and removes the journal
entry after the copy succeeds. It refuses to overwrite an existing file.
The remote version stays untouched. Remount, compare the versions and
merge the changes you want to keep. Refresh any affected
[offline pin](cache.md#pin-files-for-offline-use) before going offline.

## Resolve a folder collision

The client requests exclusive creation. If another device created an
ordinary directory with the exact name, it merges the remote listing with
the local tree. New files still require unused names.

A file, shortcut or different spelling at the folder's path blocks the
branch. Its children stay local. To continue the upload, move the conflicting
item on OneDrive, then run `sync` with the mount stopped.

To abandon a pending branch, copy out the files you need or use `rescue`
while unmounted. Confirm that you have the copies. In the write-back mount,
use `rmdir` on **empty, still-pending** directories, deepest first. Cancelling
a pending directory leaves remote items untouched. Check `status` first:
once a directory has synced, [removing it can recycle the remote folder](filesystem.md#remove-files-and-folders).

[Diagnostics](diagnostics.md) · [Back to the README](../README.md)
