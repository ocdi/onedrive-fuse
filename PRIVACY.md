# Pilvora privacy policy

Last updated: 1 January 2027

This policy covers the `pilvora` Linux client, Pilvora and
the project's file manager integration.

**Your computer connects directly to Microsoft.** The project runs no
server that receives your files, passwords or sign-in tokens. The client
does not send usage analytics or automatic crash reports to the maintainers.

## Sign-in and cloud access

You sign in on Microsoft's website. Microsoft issues tokens that let the
client act on your behalf. The public application ID identifies the app.
It does not give the maintainers access to your account.

The client requests access based on the features you choose:

- Read-only access lets it list folders, read file contents and check for
  changes. Writable access also lets it save, move, delete and share items.
- Shared folders and SharePoint can require broader access to files you
  can reach, your account details and site information. Selecting a folder
  limits what the mount shows. Microsoft may grant access beyond that folder.
- Shared folder setup sends the encoded link to Microsoft Graph. Microsoft
  requires `Files.ReadWrite` for lookup during read-only setup. Choosing
  immediate uploads requests `Files.ReadWrite.All` and allows changes to
  shared files. A saved profile stores the drive, folder and user IDs and requests
  `User.Read` to check the account. It retains a private cache across mounts.
  The original link is discarded. Without a profile, `mount-link` uses a
  temporary cache removed on normal exit.
- `offline_access` lets the client refresh sign-in tokens. A mount or login
  service can continue checking for changes in the background.

Microsoft processes sign-in and network information, including your IP
address, and the requests needed to perform these operations. If you invite
someone, the client sends the recipient address and any invitation message
to Microsoft. Sharing links can give others access according to the audience
you select.

See the [permissions by feature](docs/setup.md#register-a-microsoft-application)
and the [Microsoft Privacy Statement](https://privacy.microsoft.com/privacystatement).
Work and school accounts may also be subject to your organization's policies.

## Data on your computer

- **Profiles** store settings such as the application ID, tenant, folder,
  mount location and access mode.
- **Credentials:** Access tokens stay in memory. If you choose to remember
  sign-in, the client saves refresh tokens and session URLs for resumable
  multi-chunk uploads in Linux Secret Service, such as GNOME Keyring.
  Other applications with access to your unlocked keyring
  may be able to read them.
- **Local files:** The client keeps directory listings, file names, identifiers,
  cached file contents, pending changes and recovery information across
  sessions. This includes shared file contents fetched on demand. Shared
  ranges can remain on disk after access is revoked until eviction or
  `cache clear`. On remount the client rechecks access before serving them.
  During a mount, cached reads can continue until a change is detected.
  Sync status stores operation times and up to 100 recent
  entries per profile, including paths of files downloaded on demand
  and both names for moves. For shared downloads this includes the shortcut
  name and the path below it. These names can remain in recent history
  after access is removed. Partial reads, including previews, can appear
  in history along with byte counts for reads and transfers. File sizes
  and a fingerprint of the file ID and version
  let the client match a partial download with its completion.
  While download progress is enabled (the default) or Sync status is open,
  the tray requests active file names and byte counts over a local socket
  restricted to your user. Live progress stays in memory. Full downloads
  lasting over two seconds can show the filename without its folder on
  your desktop, including during screen sharing. Disable this window in
  **Settings → General → Show download progress after two seconds**.
  Cancel sends a temporary transfer ID over a separate same-user socket.
  Other processes running as your user can also request cancellation.
  To suppress automatic retries for three seconds, the mount reads the
  requesting thread's process ID from `/proc` and keeps recent cancellation
  times, process IDs and file inode numbers in memory.
  The optional GNOME Shell extension matches the application and the
  fixed window title to position the popup. It doesn't request transfer data.
  Entries older than 24 hours are hidden and removed the next time the
  client opens the cache or records a completion.
  **The client does not encrypt the cache or write journal.**
  Keep the [profile and state directories](docs/profiles.md#find-your-profile)
  private. Consider disk encryption on shared or portable computers.
- **Other applications** with access to the mount can read files and trigger
  downloads. File managers, editors and search tools may keep their own
  thumbnails, backups or indexes.
- **Optional [OneDrive thumbnails](docs/nautilus.md#experimental-onedrive-thumbnails)**
  store previews, local file URIs, sizes and modification times in the
  desktop thumbnail cache. These can remain after unmounting, signing out
  or clearing the OneDrive cache. This includes previews from shared
  folders, even after the owner revokes access.
- **Diagnostics:** Terminal output and system logs can contain private paths
  or sign-in details. Review the [diagnostics guide](docs/diagnostics.md)
  before sharing any output.

## Sign out and remove data

1. Check `pilvora status` and [recover any unsynced changes](docs/recovery.md)
   before removing local data. Even if the queue is empty, run
   `pilvora cache stats` and back up any local-only directories.
   These files have no cloud copy.
2. Stop the mount and disable any unwanted login service. Run
   `pilvora logout` to remove saved sign-ins and upload session URLs.
   For a named profile, use `pilvora --profile NAME logout`.
3. To withdraw consent, remove the app's permissions in your Microsoft
   account or contact your organization's administrator. Signing out locally
   leaves Microsoft consent in place.
4. `pilvora cache clear` removes clean, unpinned content from an
   unmounted profile. Metadata, pins and pending work remain. For complete
   local removal, delete only the affected profile's configuration and state
   after checking for other profiles and saving anything you need. Remove
   any separate log files and backups according to your own retention needs.
5. For complete removal, also check the desktop thumbnail cache under
   `$XDG_CACHE_HOME/thumbnails` (normally `~/.cache/thumbnails`). Use
   your desktop's thumbnail cleanup controls or remove entries for the
   former mount's file URIs. The cache also contains unrelated previews.
   Logout, unmounting, and revoking shared access leave completed PNGs
   and their embedded file metadata there.

## Project website

The website uses static pages with no project analytics or advertising
cookies. When you visit a page, the hosting provider processes information
such as your IP address and the requested URL to deliver and protect the
site. The site does not handle Microsoft sign-in. Following a link to GitHub
or Microsoft takes you to a service with its own privacy practices.

## Questions and changes

For general questions, use the [project issue tracker](https://github.com/ocdi/pilvora/issues).
Issues are public. Keep account details, tokens, sharing links, private paths
and unredacted logs out of reports. We will update this document and its
date when the client's data handling changes.
