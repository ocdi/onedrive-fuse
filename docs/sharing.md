# Sharing and shared folders (experimental)

## Mount a folder from a link

In **Manage profiles → Add profile**, choose **Shared folder link**. Paste
the folder link, choose an empty local folder and sign in with the account
that received the invitation. Check the resolved folder name before choosing
**Finish**. Select **Remember sign-in** to use the desktop keyring and
optionally mount at login. The folder appears in Files or Dolphin at the
chosen location. No shortcut in My files is required.

To create a named profile from a terminal, run the following and paste the
link at the hidden prompt. Omit `--remember` to sign in on each mount.

```sh
mkdir -p "$HOME/Shared"
pilvora --profile shared mount-link "$HOME/Shared" --remember
```

Press Ctrl+C to unmount. Use `pilvora --profile shared mount` next time.
The profile stores the owner drive, folder and signed-in user IDs. Each
mount checks the account and direct folder access before reusing the
profile cache. A renamed folder keeps its ID. Use a new profile to change
the target. Edit startup and storage in **Manage profiles**.

**Read only** is the default. To save changes online, choose **Read and
write · immediate uploads** under **File access** during setup or in the
profile's settings. In a terminal, add `--write` to the named `mount-link`
command above to save that choice. For one mount of an existing profile,
use `pilvora --profile shared mount --write` or
`pilvora --profile shared mount --read-only`. These overrides leave the saved
mode unchanged.

Changes and deletions affect the owner's files. Pilvora requests
`Files.ReadWrite.All` for writable access. Microsoft still checks permissions
on each item, and may refuse writes to a view-only share. Saves wait for
upload on sync or close. A failed upload stays in the profile cache. Check
**Sync status** and the remote file, then unmount and run
`pilvora --profile shared sync` to [retry online](recovery.md#retry-online).
This requests write access for the retry and leaves the saved mount mode
unchanged, including after a one-off `mount --write`. Background uploads and
offline edits are unavailable.

Writable mounts require a named profile so unsynced edits survive unmounting.
For a temporary read-only session, run `pilvora mount-link "$HOME/Shared"` without
a profile. It uses a fresh sign-in and removes its private temporary cache
on normal exit. A crash may leave files in the system temporary directory.

- Use a folder link from `1drv.ms`, `onedrive.live.com` or a tenant on
  `sharepoint.com`. File links and nested shortcuts are unsupported.
- Pilvora requests a [metadata preview](https://learn.microsoft.com/en-us/graph/api/shares-get?view=graph-rest-1.0)
  and checks that your account can open the folder directly by ID. If it
  cannot, review the invitation in OneDrive before retrying. Links that only
  work anonymously or require a password may be unavailable.
- For read-only setup, Microsoft requires `Files.ReadWrite` to resolve a link. Pilvora also requests
  `Files.Read.All` to read shared files and `offline_access` for token renewal.
  Use `--client-id` and
  `--tenant` for a custom registration.
- Saved profiles also request `User.Read` to check the signed-in account.
  Remounting read-only by ID skips link lookup and requests only read permissions
  and token renewal. The original link is never saved in the profile.
- Listings refresh on access. There is no background change feed, offline
  mounting, pinning or automatic discovery. A saved profile retains cached
  content on disk. Cached bytes can remain available during a session after
  access changes. Link expiry does not remove independent account access.

## Inspect and add access

On a running online mount, select one synced file or folder in Files and
choose **OneDrive → Share…**. Click the initials beside **Manage access**
to see **People**, **Groups / family** and **Links**. Read-only mounts open
there directly. **Back to Share** keeps your draft invitation.

Expand a link to see the names, password requirement and expiration Microsoft
reports. A name can appear under both People and Shared with. This alone
doesn't establish whether the person also has independent access. Edit link
settings on the OneDrive website. **Copy link** copies an
existing URL without creating new access. Microsoft may hide some grants,
URLs or inheritance details, especially for non-owners. An empty list does
not establish that a file is private.

On a writable mount, choose **Specific people** and enter up to 20 email
addresses separated by commas. Recipients must sign in. You can add an
invitation message or turn off the email. To create a link instead, choose
**Anyone in my organization** (work or school only) or **Anyone with the
link**. The latter allows access without signing in. Your organization can
restrict either option.

Access defaults to view. Select **Allow editing** only if needed. Choose
**Review…** and check the item, recipients or audience, and access level
before **Grant access**. Sharing a folder can expose current and future
contents. OneDrive may return an existing link. Use **Copy link** to copy it.
If invitations partly fail or the result is uncertain, refresh permissions
before trying again.

### Change a person's direct access

On a writable mount, open **Manage access → People** and click the
**Can edit** or **Can view** pencil button beside the person's name.
Select **Can edit**, **Can view** or **No direct access**, then **Apply**.
Removing access requires an additional confirmation. Other permissions,
including group access and sharing links, still apply. Disabling a sharing
link also leaves direct permissions in place.

The button appears only for individual read or write permissions that
Graph identifies separately from links. Owner, inherited and ambiguous
entries are protected. OneDrive Personal sometimes attaches the owner's
URL to a person's direct permission. The client checks the matching owner
record and recipient identity before allowing changes. Use the website
if the button is unavailable.

### Remove link access

On a writable mount, **Disable link…** stops that link working for **everyone**
after confirmation. Anyone and organization links cannot exclude just one person.
For a **Specific people** link on a work or school account, use **Remove
person…** beside a listed email address to remove only that recipient from
that link. Other links, group memberships and direct grants can still give
them access.

The dialog refreshes after a change. If the link is inherited, Microsoft
hides its details, or you need to change link settings, use OneDrive
on the web.

### CLI

The CLI uses your running profile and paths relative to the mount. Browse
the parent directory first so the client can verify the selected version.

```sh
pilvora share list /Documents/report.pdf
pilvora share invite /Documents/report.pdf
pilvora share invite /Documents/report.pdf --message
pilvora share direct /Documents/report.pdf view
pilvora share direct /Documents/report.pdf edit
pilvora share direct /Documents/report.pdf remove
pilvora share revoke /Documents/report.pdf
pilvora --profile work share link /Documents --organization
pilvora share link /Documents/report.pdf --anyone
```

`direct` lists only people eligible for the requested change. Choose a
number and confirm the person, path and action. Press Enter to cancel.
`remove` leaves access through groups and links intact. Use `revoke` to
review and disable a link or remove a supported link recipient instead.

`invite` prompts for addresses. Use `--message` to enter a one-line
invitation message (up to 500 characters) or `--no-email` to skip notifications.
With `--message`, review the message and recipients, then type `send` and
the displayed six-digit code to confirm. Press Enter to cancel.
Both `invite` and `link` require confirmation and accept `--edit`. `list`
omits URLs unless you pass `--links`. Treat link output and clipboard
contents as sensitive. Anyone links can be forwarded.

These actions use the mount's existing delegated file permissions. They
exclude mount roots, Trash, local-only items and incoming shortcuts. The
client checks the item ID and version again before granting access by ID.
Graph does not guarantee an atomic version check on sharing requests.
If the item changes, refresh the selection. The one-use review expires
after ten minutes. Sharing permissions and URLs are not saved to the cache.

## Incoming shortcuts

Use **Add shortcut to My files** on the OneDrive website for a folder
someone has shared with you. Enable shortcuts in your profile to open
that folder on Linux. The mount does not list **Shared with me** or open an
arbitrary sharing URL. Folders you own and share with others continue to
work as ordinary folders.

## Enable shared folders

1. On your [app registration](setup.md#register-a-microsoft-application),
   allow the delegated Graph permission `Files.Read.All` for read-only access
   or `Files.ReadWrite.All` for either writable mode. These permissions cover
   files the signed-in account can access across drives. The owner still
   decides what you can edit. Your organization may require administrator approval.
2. In **Pilvora → Add profile**, choose file access and check
   **Enable shared folder shortcuts** before signing in. Select the drive
   root or an ordinary folder containing the shortcut.
3. For an existing profile, [upgrade the client and service](profiles.md#upgrade-an-installed-service),
   then use **Configure profile** and confirm the restart if mounted. Keep the same account
   and tenant. Writable and read-only credentials are separate. If the
   saved sign-in lacks consent, use **Sign-in options → Sign in again**.

For a foreground session with an existing, unmounted profile:

```sh
pilvora mount --read-only --shared-folders
# Or enable editing, with background uploads on your own drive:
pilvora mount --write --write-back --shared-folders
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
errors. Check **Manage profiles** or run `pilvora status` with the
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
  downloads. [Shared listings](#browsing-during-previews) are due for a
  check on access after 15 seconds or a shorter `ttl`. Recent names and
  counts can appear immediately, including after a remount.
  [Video downloads](cache.md#how-reads-use-the-cache) follow the profile's
  policy when buffering and space permit. Verified ranges and videos share
  the profile's disk cache budget and eviction
  policy. A separate in-memory buffer holds up to 64 MiB or 256 ranges.
  After a remount the first use of retained bytes checks the shortcut
  and the file at its owner-relative path, including ID, version and size.
  Later reads of verified ranges, including after a seek or reopen, make
  no content or permission requests. Directory lookups can still contact
  OneDrive.

  **A remote revocation or edit can go unnoticed until unmount.** Known
  access failures, changes detected by shared listings or delta, and
  local shared writes require verification again. Invalidated bytes can
  remain on disk until eviction or `cache clear`. A zero disk cache limit
  permits only memory buffering. Set `ttl = 0` to disable both shared
  range caches and directory reuse. **Sync status** shows
  active downloads and records partial and completed downloads under a verified
  shortcut path. Read-ahead counts toward completion on that handle.
  Several shortcuts can lead
  to the same destination, so this may
  differ from the shortcut you used. Applications can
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
`pilvora status --watch` to see active and queued reads. A
request interrupted while queued skips the download. Linux can delay the
final close until a read finishes, and a network request already in progress
can still complete.

Files counts sibling folders one at a time. With [background refresh](cache.md#directory-refresh)
enabled, the client can return cached names, metadata and counts throughout
a shortcut while it checks for changes. Each folder needs one visit to
populate its listing. Checks run on access, so idle shortcuts generate no
polling traffic.

Your drive's delta feed covers the shortcut itself. Where Graph supports
[folder-scoped delta](adr/0015-shared-delta.md), the client also keeps a
separate cursor for the destination. One quiet check can cover many nested
listings and duplicate shortcuts. On a change the client fetches fresh
listings as needed. Other destinations keep their own caches.

**Privacy:** With scoped delta, the profile's private SQLite index stores
visited folder paths, names, versions, sizes, timestamps and the cursor.
After idle time or a remount, Files can show cached names and counts
immediately while the client checks the shortcut and destination in the
background. If the owner revoked access, you may still see those names
until the client detects the change. A failed access check discards the
destination's listings. File downloads and saves have their own checks:
an empty delta response alone cannot authorize them. The next shared mount
removes listings last fetched more than a day ago.

If Graph rejects folder delta, the mount uses in-memory listings and
checks them by listing the folder again. If the folder itself is
unavailable, Files can show an error. `delta_interval = 0` disables shared
snapshot restoration and background checks; `ttl = 0` also disables
in-memory listing reuse.

## Compatibility

**[Personal Vault is unsupported (issue #2)](https://github.com/ocdi/pilvora/issues/2).**
Use [OneDrive on the web](https://onedrive.live.com/) for the additional
identity check. Unlocking it there does not unlock it in the mount.
Microsoft Graph can present the vault as an incoming shortcut. The client
asks Graph to omit it when listing a personal drive root. An older cached
shortcut can appear briefly until that listing refreshes. Folders you
name “Personal Vault” are never filtered by name.

Personal OneDrive can return the same hexadecimal drive ID in different
letter cases on the shortcut and the owner's files. The client accepts
that difference for 16-digit hexadecimal owner IDs. Item IDs, file
versions and opaque drive IDs must still match exactly.

Tests cover editing and transfers on simulated drives with Linux FUSE.
Live checks cover personal shared folder listings, file metadata and
[folder delta round trips](development.md#live-graph-delta-test).
[Two-account verification](adr/0002-shared-shortcuts.md#acceptance-checks)
is still needed, including work tenants, cross-tenant access and SharePoint
transfers requiring a token for a different host. If Graph omits the owner
drive or folder ID, the shortcut is skipped. If identity, permission or
file-version checks fail, the operation fails.
