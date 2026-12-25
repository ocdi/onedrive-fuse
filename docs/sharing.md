# Shared folders (experimental)

Use **Add shortcut to My files** on the OneDrive website for a folder
someone has shared with you. The prototype can open that shortcut from
your Linux mount. It does not enumerate **Shared with me** or open an
arbitrary sharing URL. Folders you own and share with others continue to
work as ordinary folders.

## Enable shared folders

1. On your [app registration](setup.md#register-a-microsoft-application),
   allow the delegated Graph permission `Files.Read.All` for read-only access
   or `Files.ReadWrite.All` for either writable mode. These permissions cover
   files the signed-in account can access across drives. The owner still
   decides what you can edit. Your organization may require administrator approval.
2. In **OneDrive Activity → Add profile**, choose file access and check
   **Enable shared folder shortcuts** before signing in. Select the drive
   root or an ordinary folder containing the shortcut.
3. For an existing profile, [upgrade the client and service](profiles.md#upgrade-an-installed-service),
   unmount first, then use **Configure profile**. Keep the same account
   and tenant. Writable and read-only credentials are separate. If the
   saved sign-in lacks consent, use **Sign-in options → Sign in again**.

For a foreground session with an existing, unmounted profile:

```sh
onedrive-fuse mount --read-only --shared-folders
# Or enable editing, with background uploads on your own drive:
onedrive-fuse mount --write --write-back --shared-folders
```

Add `--no-remember` to sign in for this session without using the keyring.
To save the choice, set `shared_folders = true` in the profile and choose
`mode = "read-only"`, `"write"` or `"write-back"`.

## Editing and moving files

**Edits and deletions affect the owner and everyone using the shared folder.**
Open the shortcut to create files and folders, edit files, rename or move
items within the destination, or recycle files where Microsoft permits it.
Removing an empty folder requires [safe conditional deletion](filesystem.md#remove-files-and-folders).
Moving a shortcut itself, replacing it or sending it to Trash is blocked.

To move a file from your drive into a share, use **Cut → Paste** in Files
or `gio move`. Cross-drive rename returns `EXDEV` so the application can
copy the file and remove the source after the copy succeeds. This is a
transfer through your computer. It can use bandwidth and disk space, and
an interruption can leave both copies. For important data, copy first,
verify the destination online, then remove the source.

Shared files require a connection, including in write-back mode. An edit
uses a private working copy. Opening an existing file for partial changes
downloads it in full. Creating a new file first reserves an empty file
online. Saving on `fsync` or close waits for Microsoft. An editor may
create a temporary file in the owner's folder. A denied or interrupted
save can leave an empty file or temporary file there.

### Recover a failed save

If access changes, another person edits the file, or the upload fails,
the application can receive a save error. Some applications ignore close
errors. Check **OneDrive Activity** or run `onedrive-fuse status` with the
appropriate profile. A `shared-edit` line identifies a private `data` file
under `shared-edits/edit-…` in the profile state directory. `info.json` beside
it records the original path within the destination and its opaque key.

Copy `data` somewhere safe, compare it with the online version and confirm
the destination before uploading again. A crash can leave a partial working
copy or an already committed edit. Remove that individual recovery directory
only after checking the result. Cache cleanup, background sync and ordinary
conflict review leave these copies alone. See [ADR 0013](adr/0013-shared-writes.md).

## What to expect

- In [GNOME Files](nautilus.md#read-the-emblems), purple people indicate
  sharing on this drive. Shortcuts to other drives and their contents
  show a teal person with an inward arrow and a blue cloud.
  **Properties → OneDrive** shows the destination folder, owner when
  supplied by Graph and the access provided by this mount.
- The client checks the shortcut and file version for each range it
  downloads. Shared listings stay in memory and are due for a check after
  15 seconds or a shorter `ttl`. [Repeat visits](#browsing-during-previews)
  can show the previous names and counts during the check.
  A file can use [verified read-ahead](adr/0011-shared-reads.md) for up to
  five seconds while the same handle continues reading in order. Set
  `ttl = 0` to disable this buffering and directory reuse. The owner's
  file bytes stay out of the persistent drive cache. Applications can
  still save copies or thumbnails. Offline mounts and recursive pins skip
  shortcuts. Availability summaries cover ordinary descendants only.
- Each shortcut is a generated relative symlink into `.shared-dest`.
  On writable mounts this directory is protected and lists no keys, so a
  recursive scan of the mount without link following skips the targets.
  **A known `.shared-dest/<key>/…` path has the same permissions as the
  shortcut.** Recursive commands that follow links or operate inside the
  destination can delete the owner's files. Read-only mounts list the keys. Two
  links to one folder share a stable key within the profile. After a
  remount, browsing a cached parent can restore the link from its name
  and IDs. The owner and destination labels return after the background
  check. Some editors show
  the resolved path. Links inside someone else's folder are skipped.
- If a real item at the root uses the name `.shared-dest` in any case,
  shortcuts are disabled for that mount. Real data is preserved. If
  that happens during a session, a real child named exactly like an
  already issued key is inaccessible until remount to prevent redirection.
- Use OneDrive on the web to remove or move a shortcut. Deleting, renaming
  and moving shortcuts to Trash from this mount are blocked. Managing
  sharing permissions still requires OneDrive on the web.

## Browsing during previews

Thumbnailers may keep reading files after you leave the folder. Ordinary
and shared range downloads have separate workers. Use
`onedrive-fuse status --watch` to see active and queued reads. A
request interrupted while queued skips the download. Linux can delay the
final close until a read finishes, and a network request already in progress
can still complete.

Files counts sibling folders one at a time. With [background refresh](cache.md#directory-refresh)
enabled, the mount can show a shortcut's last verified top-level names,
metadata and count while it rechecks access. The listing must be less than
five minutes old and from this mount. This means you might briefly see names
after the owner changes a folder or revokes access. A failed check discards
the snapshot. Downloads and saves still require verification. First visits,
older listings and expired subfolders inside a shortcut wait for Microsoft.

## Compatibility

Personal OneDrive can return the same hexadecimal drive ID in different
letter cases on the shortcut and the owner's files. The client accepts
that difference for 16-digit hexadecimal owner IDs. Item IDs, file
versions and opaque drive IDs must still match exactly.

Tests cover editing and transfers on simulated drives with Linux FUSE.
Live checks so far cover a personal shared folder listing and file metadata.
[Two-account verification](adr/0002-shared-shortcuts.md#acceptance-checks)
is still needed, including work tenants, cross-tenant access and SharePoint
transfers requiring a token for a different host. If Graph omits the owner
drive or folder ID, the shortcut is skipped. If identity, permission or
file-version checks fail, the operation fails.
