# Shared folders (experimental)

Use **Add shortcut to My files** on the OneDrive website for a folder
someone has shared with you. The prototype can open that shortcut from
your Linux mount. It does not enumerate **Shared with me** or open an
arbitrary sharing URL. Folders you own and share with others continue to
work as ordinary folders.

## Enable browsing

1. Allow the Microsoft Graph delegated permission `Files.Read.All` on
   your [app registration](setup.md#register-a-microsoft-application).
   This allows the app to read files the signed-in account can access,
   including files outside its own drive. Your organization may require
   administrator approval. Ordinary OneDrive mounts still use `Files.Read`
   or `Files.ReadWrite`.
2. In **OneDrive Activity → Add profile**, select **Read only** and
   **Browse shared folder shortcuts** before signing in. Pick the drive
   root or an ordinary folder containing the shortcut. For an existing
   profile, unmount it first and use **Configure profile**. Set **File access**
   to **Read only**, check **Browse shared folder shortcuts**, then select
   **Continue**. Read-only and writable sign-ins are separate. The first
   switch from write-back may require signing in and granting `Files.Read.All`.
   If the saved read-only sign-in lacks consent, select **Sign in again**
   under **Sign-in options**. Leave the tenant unchanged.
3. Open the shortcut in your file manager. The **entire mount is read-only**.
   Use a separate [profile](profiles.md#find-your-profile) and an empty
   mount folder to keep another mount writable.

For a foreground session with an existing, unmounted profile:

```sh
onedrive-fuse mount --read-only --shared-folders
```

Add `--no-remember` to sign in for this session without using the keyring.
To save the choice, set `mode = "read-only"` and `shared_folders = true`
in the profile. Use a matching client and [login service](profiles.md#upgrade-an-installed-service).
Disable the setting before switching to writable access.

## What to expect

- In [GNOME Files](nautilus.md#read-the-emblems), purple people indicate
  sharing. A shared shortcut and its contents also have a blue cloud.
  **Properties → OneDrive** shows the destination folder, owner when
  supplied by Graph and the access provided by this mount.
- The client checks the shortcut and file version for each range it
  downloads. It keeps shared directory names in memory for up to 15 seconds.
  A file can use [verified read-ahead](adr/0011-shared-reads.md) for up to
  five seconds while the same handle continues reading in order. Set
  `ttl = 0` to disable this buffering and directory reuse. The owner's
  file bytes stay out of the persistent drive cache. Applications can
  still save copies or thumbnails. Offline mounts and recursive pins skip
  shortcuts. Availability summaries cover ordinary descendants only.
- Each shortcut is a generated relative symlink into `.shared-dest`.
  The hidden folder lists destinations discovered while browsing. Two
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
  and moving shortcuts to Trash from this mount are blocked. The prototype
  never changes the owner's data or grants permissions.

## Browsing during previews

Thumbnailers may keep reading files after you leave the folder. Shared file
downloads run separately from directory listings and lookups. Use
`onedrive-fuse status --watch` to see active and queued shared reads. A
request interrupted while queued skips the download. Linux can delay the
final close until a read finishes, and a network request already in progress
can still complete. [Cached ordinary folders](cache.md#directory-refresh)
can display while the mount checks for changes. Uncached folders and expired
listings in a shared destination still wait for Microsoft.

## Compatibility

Personal OneDrive can return the same hexadecimal drive ID in different
letter cases on the shortcut and the owner's files. The client accepts
that difference for 16-digit hexadecimal owner IDs. Item IDs, file
versions and opaque drive IDs must still match exactly.

Tests cover simulated drives on Linux FUSE and a live personal shared
folder listing with file metadata checked by path and ID.
[Two-account verification](adr/0002-shared-shortcuts.md#acceptance-checks)
is still needed, including work tenants, cross-tenant access and SharePoint
transfers requiring a token for a different host. If Graph omits the owner
drive or folder ID, the shortcut is skipped. If identity, permission or
file-version checks fail, the read fails.
