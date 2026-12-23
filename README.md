# onedrive-fuse

An experimental Rust client that mounts OneDrive and
[SharePoint Online document libraries](#sharepoint-online) on Linux. Browse
folders without downloading their contents. Read a file to fetch the needed
byte ranges, then reuse them while its Microsoft Graph item ID and eTag match.

The mount is **read-only by default**. With `--write` you can create files
and folders, edit files, rename or move items, and remove files. Try it with
disposable files first. Personal sign-in, a range read, uploads, renames and
a delta cursor round trip have been observed live. The write-back cache has been tested
with the local backend. SharePoint discovery and transfer authentication have
local tests and still need verification with a real Microsoft 365 tenant.

## Install a Linux package

[Releases](https://github.com/ocdi/onedrive-fuse/releases) and
[Actions builds](https://github.com/ocdi/onedrive-fuse/actions/workflows/build.yml)
include the CLI, the [GTK tray application](gui/README.md) and the
**OneDrive Activity** launcher together. Choose the `.deb`, `.rpm`,
`.pkg.tar.zst` or `.tar.gz` for `uname -m`. See
[Linux packages](packaging/README.md) for checksums and local builds.

On Ubuntu, in a directory containing just the desired build:

```sh
sudo apt install ./onedrive-fuse-*-linux-"$(uname -m)".deb
```

For a new installation, run `onedrive-fuse setup` as your regular user.
In the examples below, use `onedrive-fuse` in place of `target/debug/onedrive-fuse`
when using the installed CLI.

Upgrades preserve your configuration and keyring. Existing login services
have their own executable copies. To update one, close files and tabs on
that mount, then run `/usr/bin/onedrive-fuse service stop` followed by
`/usr/bin/onedrive-fuse service install`, adding `--profile NAME` before
`service` only for a named profile.

## Build and try it locally

Use Linux, Rust 1.89 or later, Cargo, a C compiler for bundled SQLite, and
`fusermount3` with access to `/dev/fuse`. On Debian and Ubuntu the system
packages are `build-essential` and `fuse3`. Run the mount as your ordinary user.

```sh
cargo build --locked
demo=$(mktemp -d)
mkdir "$demo/remote" "$demo/mnt"
echo "Hello from the drive" > "$demo/remote/notes.txt"
target/debug/onedrive-fuse --state "$demo/state" mount "$demo/mnt" \
    --local "$demo/remote" --write &
```

After the mount starts, use the same shell:

```sh
ls -l "$demo/mnt"
ls -A "$demo/state/files"       # empty: listing only fetched metadata
cat "$demo/mnt/notes.txt"
ls -A "$demo/state/files"       # one cached file
echo "Edited through FUSE" >> "$demo/mnt/notes.txt"
mv "$demo/mnt/notes.txt" "$demo/mnt/ideas.txt"
cat "$demo/remote/ideas.txt"
fusermount3 -u "$demo/mnt"
wait
target/debug/onedrive-fuse --state "$demo/state" status
```

The local backend uses a trusted test directory and skips symlinks. Changes
affect that directory. Keep it separate from the mount and state directories.

## Set up once and start on login

`personal` is an example profile name. If you set up the default profile
(`onedrive-fuse.service`), omit `--profile personal` from these commands.
To update that service, close files and file manager tabs on the mount,
then run `target/debug/onedrive-fuse service stop` followed by
`target/debug/onedrive-fuse service install`. Your existing settings apply.

With a Microsoft application ID (see [Connect to OneDrive](#connect-to-onedrive)),
close files and stop any existing mount of this profile. Run the wizard as
your usual desktop user:

```sh
target/debug/onedrive-fuse --profile personal setup
```

Press Enter to accept a default. For a personal account signed in through
`common`, keep that tenant. Select `read-only`, `write` (synchronous uploads)
or `write-back` (background uploads). Choose **yes** to remember sign-in in
the desktop keyring and **yes** to install the service. The installer checks
sign-in in your terminal, starts the mount immediately and enables it for
future logins. It needs a systemd user session and an unlocked Secret Service
keyring. No `sudo` or system-wide unit is needed.

If you skip the service, mount in the foreground with
`target/debug/onedrive-fuse --profile personal mount`. To enable login
startup later, stop the foreground mount and run `service install`.

```sh
target/debug/onedrive-fuse --profile personal service install
target/debug/onedrive-fuse --profile personal service status
target/debug/onedrive-fuse --profile personal status          # unsynced files and folders
target/debug/onedrive-fuse --profile personal status --details
target/debug/onedrive-fuse --profile personal status --watch  # every two seconds
target/debug/onedrive-fuse --profile personal cache stats
target/debug/onedrive-fuse --profile personal service restart
target/debug/onedrive-fuse --profile personal service stop
target/debug/onedrive-fuse --profile personal service start
journalctl --user -u onedrive-fuse@personal.service -e
```

`service stop` stops the current mount. `service uninstall` stops it,
disables login startup and removes only the generated unit and its executable.
Your config, cache, pending edits and keyring entries remain. The installer
copies the running binary to `~/.local/lib/onedrive-fuse/onedrive-fuse@personal`
so removing `target/` won't break startup. To upgrade, run `service stop`
and then `service install` using the new binary. For a CLI on your PATH,
you can also use `cargo install --locked --path .`.

At login the service retries failures every 30 seconds, for example while
waiting for networking or the keyring. It never starts an interactive login.
If a saved sign-in expires or you change access mode, stop the service,
use `logout` if needed, then run `service install` again. Check `service
status` and the journal if the mount doesn't appear. The journal can include
paths in error messages.

### Profile configuration

The wizard writes `~/.config/onedrive-fuse/profiles/personal.toml` (mode
0600). A second profile such as `work` gets its own file, cache, sign-in and
service; choose a different mount directory. Without `--profile`, the file is
`~/.config/onedrive-fuse/config.toml` and the unit is `onedrive-fuse.service`.
An absolute `XDG_CONFIG_HOME` replaces `~/.config`, including for the
`systemd/user` unit directory.

```toml
client_id = "YOUR-APPLICATION-CLIENT-ID"
tenant = "common"
folder = "/"
mountpoint = "~/OneDriveMount"
remember = true
mode = "write-back"
cache_mib = 1024
ttl = 15
delta_interval = 30
verbose = false
log_file = "~/onedrive-fuse.log"  # optional
```

Use absolute local paths or `~/...`. Optional `state` sets the base directory
before `profiles/<name>` is appended. Keep passwords, client secrets and
tokens out of this file. Editing the file takes effect on the next mount or
`service restart`. Rerunning setup rewrites it after confirmation.

For foreground commands, explicit arguments override environment values,
which override TOML defaults. `mount --read-only` temporarily disables writes;
`mount --write` selects synchronous uploads and `mount --write --write-back`
selects background uploads. `--no-remember` skips the keyring. An explicit
`--local` test mount ignores the profile's TOML settings. Services use the saved
profile, independent of shell flags and `ONEDRIVE_*` environment overrides.

## Connect to OneDrive

1. Register a public client application in Microsoft Entra. To use both a
   personal and work account, choose **Accounts in any organizational
   directory and personal Microsoft accounts**. Under **Authentication**, enable **Allow public client
   flows** for [device code sign-in](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-device-code).
2. Add Microsoft Graph **delegated** `Files.Read` permission. For uploads add
   `Files.ReadWrite`. The client requests `offline_access` to refresh tokens
   during a mount. By default, it keeps tokens in memory and prompts again
   on restart. See `--remember` below for optional keyring storage.
   No client secret is needed. Some organizations block device sign-in.
3. In **App registrations → your app → Overview**, copy the **Application
   (client) ID**. For a single-tenant registration, also copy the **Directory
   (tenant) ID**. These are separate GUIDs. Create a folder called `FuseTest`
   in your OneDrive, then run:

```sh
read -rp 'Application (client) ID: ' ONEDRIVE_CLIENT_ID
export ONEDRIVE_CLIENT_ID
export ONEDRIVE_TENANT=common       # select the personal account at sign-in
mkdir -p "$HOME/OneDriveMount"
target/debug/onedrive-fuse --profile personal-test mount "$HOME/OneDriveMount" --folder /FuseTest
```

Follow the sign-in prompt. The process stays in the foreground. From a second
terminal, inspect `$HOME/OneDriveMount` and unmount when done:

```sh
fusermount3 -u "$HOME/OneDriveMount"
```

Close open files and move any shells out of the mount (`cd ~`) before
unmounting. Ctrl+C, SIGTERM and SIGHUP request a graceful unmount.
Linux can detach the mount while another process still holds it open.
The client reports shutdown progress on stderr and in the configured log,
including a final count of unsynced files. For a long wait it reports after
two seconds, then every ten seconds. Press Ctrl+C again for an update.
When possible it identifies processes owned by your user that have a
working directory or open handle on the mount, using Linux `/proc`.
Release those handles and the client will finish automatically.

A crash or `SIGKILL`
can leave a disconnected mount (`Transport endpoint is not connected`,
error 107). Run the mount command again with the same directory. The
client checks `/proc/self/mountinfo` and detaches a disconnected
`onedrive-fuse` mount only if it belongs to your user and matches the
directory exactly. It refuses to mount over an active mount or another
filesystem. Reopen any file manager tabs or terminals still referring
to the disconnected directory.

With the default settings, omit `--folder` to mount the whole default drive. Add `--write` to enable
changes, including file removal. The folder option limits what appears in the mount; the delegated
Graph permission covers the user's files. This client uses the global Microsoft
Graph endpoint and signs in independently of `abraunegg/onedrive`. Keep the
mount and state directory outside any existing sync tree.

### Changing the mounted folder

Reuse the same profile to switch between a folder and the whole drive.
For example, `/notes.txt` inside a `/Projects` mount uses the cache key
`/Projects/notes.txt`. Mounting the drive root exposes that same file at
`/Projects/notes.txt`, with its cached bytes, ranges and pins intact.
The client still checks the file ID and eTag. Newly visible directories
load on demand; switching folders does not trigger a full sync.

1. Unmount and check `status`. Sync or rescue outstanding edits using the
   previous folder first. The client refuses to switch with unsynced files
   or folders, including empty folders.
2. Use `mount --folder /` to override a configured subfolder, or set
   `folder = "/"` in the profile. If the subfolder came only from a CLI
   option, simply omit it. Switch back with `--folder /Projects`.
3. `cache stats` shows the last selected folder and drive-relative pins.
   `status`, `rescue` and `cache unpin` use paths relative to that selection.
   Offline mounts reopen the last selection; change folders while online.

The first online use of an older subfolder cache resolves the stored folder
ID and its ancestors through Graph. One SQLite transaction converts the old
keys, including local-only directory paths, without moving any file contents.
If the folder can't be verified, the client stops. Keep the existing state
for recovery and use a new profile if the original folder is unavailable.

### Personal and work profiles

Use separate names, directories and terminals to mount both accounts:

```sh
mkdir -p "$HOME/OneDrivePersonal" "$HOME/OneDriveWork"
target/debug/onedrive-fuse --profile personal mount "$HOME/OneDrivePersonal" \
    --tenant common --remember
```

```sh
target/debug/onedrive-fuse --profile work mount "$HOME/OneDriveWork" \
    --tenant organizations --remember
```

Set `ONEDRIVE_CLIENT_ID` in both shells. Work sign-in depends on your
organization's consent policy. For a single-tenant work app, supply its
Directory (tenant) ID instead of `organizations` and its application ID via
`--client-id`. The `--tenant` flag overrides `ONEDRIVE_TENANT`; the default
is `common`. Profiles separate data, but do not set the sign-in tenant.
Use the same profile for `status`, `sync`, `rescue` and `logout`, and repeat
the tenant and any folder selection for `sync`. Each profile uses
`<state>/profiles/<name>/`. Omitting `--profile` uses the original state
directory directly.

### SharePoint Online

Use a new profile for each document library. For example, to mount a library
from the Engineering team site alongside your personal and work OneDrives:

```sh
target/debug/onedrive-fuse --profile engineering setup \
    --sharepoint https://contoso.sharepoint.com/sites/Engineering
```

1. Use the public client registration described above with a work or school
   account. For this profile, configure delegated Microsoft Graph permissions
   `User.Read`, `Sites.Read.All` and `Files.Read.All` (use `Files.ReadWrite.All`
   for writes). Your organization may require administrator consent. These
   grants cover data the signed-in user can access beyond the mounted folder.
2. Supply the **site URL** such as `https://contoso.sharepoint.com/teams/Design`.
   Remove any library, page, sharing link or query string from the URL first.
   Keep `organizations` or specify your directory ID. Use `/` for the whole
   library or a folder within it such as `/General`. Start with `read-only`.
3. Sign in and pick a document library by number. Setup saves its Graph
   `drive_id` and defaults to `~/SharePoint/engineering`. Later mounts skip
   site discovery, even if the library was renamed. Enable the user service
   for login startup, or run `target/debug/onedrive-fuse --profile engineering mount`.

If you have the Graph **drive ID** already, use `setup --drive-id 'b!…'`
in place of `setup --sharepoint URL`. This skips the `Sites.Read.All` request
and defers sign-in until service installation or first use. `mount`, `cache pin`
and `sync` also accept `--drive-id` for use without a saved configuration.
Use the same profile and drive for each operation. OneDrive profiles
continue to request their original permissions.

The cache, delta cursor and queued edits are bound to the signed-in user's
Graph ID and library. Changing either requires a new profile. You can
[change folders](#changing-the-mounted-folder) within a library.
Offline mode reads the last saved state without checking the network or
current SharePoint permissions. Use local storage approved for this data.
Cross-library shortcuts, SharePoint lists and on-premises sites are unsupported.
Graph normally omits the folder `cTag` on SharePoint, so `rmdir` is unavailable.

Microsoft is [retiring pre-authenticated transfer URLs](https://devblogs.microsoft.com/microsoft365dev/pre-authenticated-tempauth-urls-are-retiring-move-to-microsoft-entra-id-tokens-before-april-1-2027/)
starting April 1, 2027. Signed links are used directly. When a download or
upload session requires authorization at the drive's SharePoint host, the
client requests a separate token using that host's existing delegated grants.
Your app may also need consent for equivalent **SharePoint Online** permissions.
The client never sends its Graph token to the SharePoint host.

### Sign-in troubleshooting

- **Tenant does not have a SPO license** means Graph looked for a
  work/school OneDrive in a directory without SharePoint Online. Personal
  OneDrive uses `--tenant consumers`, even if you created the app in your
  own Entra directory. The registration must accept personal accounts.
- **Property api.requestedAccessTokenVersion is invalid**: in **Entra →
  App registrations → your app → Manifest**, edit the existing fields.
  For both account types set `requestedAccessTokenVersion` **inside `api`**
  to the number `2` and top-level `signInAudience` to
  `"AzureADandPersonalMicrosoftAccount"`. Save both changes together.
  [Microsoft manifest reference](https://learn.microsoft.com/en-us/entra/identity-platform/reference-app-manifest#requestedaccesstokenversion-attribute).
- **AADSTS50059 / AADSTS50194**: a single-tenant app needs its Directory
  (tenant) ID. **AADSTS700016**: check that the application ID is correct
  and the app supports the chosen account type. **AADSTS7000218**: check
  **Allow public client flows**.
- **AADSTS9002332 during device sign-in**: Microsoft treated the registration
  as work/school-only at token exchange. Check the saved `signInAudience`
  and the application ID. For `AzureADandPersonalMicrosoftAccount`, start
  a fresh sign-in with `--tenant common` and select **Personal account**.
  A private browser window can help if a work account signs in automatically.
  Keep the same `--tenant` on later runs with `--remember`. Ordinary
  `authorization_pending` responses during consent are expected.

### Credentials and logging

`--remember` uses the Linux desktop Secret Service (e.g. GNOME Keyring) to
store the refresh token with its application ID and authority. Access
tokens stay in process memory. Use `--remember` on subsequent mounts and
syncs to reuse the saved sign-in. Read-only and writable access have
separate entries. A locked or unavailable keyring can cause an error;
there is no plaintext fallback. Credentials are protected by your desktop
keyring and accessible to applications with access to that unlocked keyring.
After unmounting, remove both entries for a profile with:

```sh
target/debug/onedrive-fuse --profile personal logout
```

This removes local credentials only. It leaves the cache, unsynced edits
and Microsoft consent intact. Log out before moving a profile directory,
since its absolute location identifies the keyring entries.

Use `-v` for timestamped diagnostic events on stderr, or
`--log-file "$HOME/onedrive-fuse.log"` to append them to a private file
(0600). Events include the operation, HTTP status and timing, Graph error
codes, cache activity and upload outcomes. Shutdown diagnostics can include
process names, PIDs and terminal numbers. The log file excludes file paths,
HTTP bodies, URLs and sign-in codes. The terminal separately displays the
interactive device code and may print file paths and Graph messages. Avoid
redirecting all stderr to a shared log. Log files do not rotate automatically.

Before creating a file, the client checks whether the name is already in use.
`check_new_upload http=404` with `result=absent expected=true` means Graph
found no item at that path. Look for `upload committed` to confirm completion.
An `itemNotFound` when updating an existing file can indicate a remote move
or deletion; check `status` for unsynced edits.

## Cache and sync behavior

`status --details` and `status --watch` report the last Graph connection
outcome, per-mount transfer counters, cache hits, last successful delta poll
and unsynced edits. A private Unix socket supplies live counters. `cache stats`
works without the mount. To reclaim disk space after unmounting, use
`cache clear` with the same profile. It retains directory metadata and
unsynced edits.

- Complete directory listings are stored in the profile's private SQLite
  database. Graph mounts check for changes at startup and then every
  `--delta-interval` seconds (default 30). The first poll obtains a
  `token=latest` baseline. Later polls follow the drive-wide change feed,
  including for a folder mount, and expire affected cached listings by ID.
  Only visited directory listings are cached. File contents stay on demand.
  Changes appear on the next lookup; an open file manager may need a refresh.
- During catch-up, cached entries can briefly reflect the previous mount.
  A successful poll allows reuse for up to an hour (or a longer `ttl`).
  With polling disabled (`delta_interval = 0`), on poll failure or with
  `--local`, `--ttl` controls refresh on access (default 15 seconds).
  `ttl = 0` bypasses listing reuse and disables polling. The kernel can cache
  attributes for another second. Delta links stay in the private database.
- Opening a file read-only fetches no content. A first read or a seek into
  uncached data fetches a 256 KiB aligned block, clipped at EOF. Sequential
  requests grow up to 4 MiB. Graph ranges are checked for the requested
  offsets, total size, and file version before they are cached. If the
  server ignores a partial request, the read fails to avoid silently
  downloading an entire large file.
- `--cache-mib` sets a soft limit (default 1024 MiB) on clean content.
  Eviction removes the least recently used ranges and closed complete
  files first. A reader can retain its current range until its next read
  or close. Unsynced edits are protected. Allow extra space for open
  files and temporary downloads.
- Opening an existing file for writing needs a complete copy, even after
  a preview. On a full-file cache miss the client downloads the whole
  version again, unless the application truncates it to zero on open.
- SQLite records each cached file's path, OneDrive ID, eTag, and write state.
  A mount owns its state directory exclusively. The default is
  `~/.local/state/onedrive-fuse`. Use a unique profile or `--state` directory
  per account and drive, and separate state for simultaneous mounts. It must
  be private (0700); its files are **unencrypted**.
- One writer per file is allowed. By default `fsync` and closing a writable handle
  synchronously upload changes. Nonempty files use a Graph upload session
  with sequential 3.125 MiB fragments. Empty files use a single PUT. The
  client checks the remote version before uploading and sends conditional
  headers. Avoid simultaneous writers on other devices: these checks do
  not lock the remote item for the duration of a transfer.

### Local-only directories

To keep new build directories on this machine, add either option to a profile
and remount:

```toml
local_only = ["node_modules", ".venv", "__pycache__", "target"]
ignore_file = "~/projects/example/.gitignore"
```

`local_only` matches directory names at any depth. `ignore_file` reads one
trusted local file with Git ignore syntax at startup, relative to the mount
root. The mount never discovers rules from remote files. Both options apply
only when creating a directory. A file pattern such as `*.log` won't exclude
individual log files. Once a directory is local, its entire tree stays local.
Preview hypothetical new paths without connecting (end directories with `/`):

```sh
target/debug/onedrive-fuse --profile personal preview /app/target/ /app/target/test /app/src/main.rs
```

Existing OneDrive directories keep syncing. Existing local-only directories
stay local even if you remove a rule. Their contents live in the profile's
`local-only/` directory, survive `cache clear`, and have **no cloud backup**.
`cache stats` lists the backing paths. Back up the state directory before
removing it. Local-only roots and their ancestors cannot be renamed through
the mount. Moving files across the boundary requires a copy; some tools
automatically copy and delete on a cross-device rename error.

Local-only roots are tied to paths. A later OneDrive item of the same name
is hidden until the local directory is removed. If a remote parent moves
or disappears, the local tree remains in the state directory at the path
shown by `cache stats`.

### Pinning and offline access

Stop the mount before changing pins. Paths start at the mounted OneDrive
folder. A pin downloads complete files and keeps them outside the normal
eviction limit. Run `cache pin` again to refresh a tree or finish a partial
download. `cache stats` shows the outcome of the last pin operation.

```sh
target/debug/onedrive-fuse --profile personal cache pin /Documents
target/debug/onedrive-fuse --profile personal mount --offline
# After unmounting, allow queued offline saves explicitly:
target/debug/onedrive-fuse --profile personal mount --offline --write --write-back
# After unmounting and reconnecting:
target/debug/onedrive-fuse --profile personal sync
target/debug/onedrive-fuse --profile personal cache unpin /Documents
```

`--offline` uses the selected state's last known metadata and makes no Graph
requests. Unavailable directories and byte ranges return a network error.
Offline mounts default to read-only even for a writable profile. With the two
write flags you can edit cached files, create files and folder trees under
known directories, and save via a temporary file. Deleting or moving
existing remote items requires connectivity. Reconnect with `sync` or an
online write-back remount. Conflicting edits stay in the journal. A pin is a
snapshot; newly added or remotely modified files require another pin to
guarantee their availability offline.

### Faster saves with `--write-back`

Add `--write-back` alongside `--write` to upload in the background:

```sh
target/debug/onedrive-fuse --profile personal --verbose --log-file "$HOME/onedrive-fuse.log" \
    mount "$HOME/OneDriveMount" --tenant common --remember --write --write-back
```

**In this mode a successful `fsync` or close confirms a local save.**
The file and journal are synced to disk and the new contents are visible
through the mount. Other devices see the change after OneDrive accepts it.
Keep the state directory on reliable local storage with room for unsynced
files and a working copy when editing an already queued file.

- `mkdir` records a new folder in the journal. You can immediately create
  subfolders, save files and browse the pending tree, even while OneDrive
  is responding to the first request. Linux can still ask for a listing
  of an **existing** destination directory before `mkdir` if its metadata
  is missing or stale. A name already visible there gives “File exists”.
- Up to three workers per mount sync independent files and folders in
  parallel. A parent folder must sync before any of its children. Workers
  wait two seconds before creating a folder or uploading a file.
  Rapid saves can share one upload. If an editor renames a new temporary
  file over a document before upload starts, the journal switches to the
  final name and keeps the document's original ID and eTag. Only the final
  contents need uploading. Removing a new file before upload cancels it.
- `rmdir` cancels an empty queued folder locally. It returns “Device or
  resource busy” while the creation request is in flight. Wait for the
  folder and its contents to sync before renaming it.
- Access to a file can wait for an upload already in progress on that file.
  Metadata refreshes, downloads and operations such as moving an existing
  remote file still use the network synchronously.
- Check progress **while mounted** from another terminal with
  `target/debug/onedrive-fuse --profile personal status`. Look for
  `0 unsynced file(s)` and no outstanding folders. A normal shutdown skips
  the delay and waits for queued uploads to finish. Wait for the foreground
  client to exit and check `status` for any failures.
- After a crash the next `--write --write-back` mount of the same profile
  resumes queued saves and reconciles interrupted folder creations. File
  uploads interrupted after they started require manual review. Keep
  `--write` alone for synchronous upload errors.

### Renaming, saving and removing files

- **Rename or move to an unused name:** `notes.txt` → `ideas.txt`. Graph
  updates the item by ID with an eTag check. A clean file can move without
  a download. Open handles follow the move; pending writes on the source
  must upload successfully first. Close files inside a folder before moving it.
- **Replace an existing file:** some editors write changes to `.notes.tmp`
  and rename it over `notes.txt` when you click Save. If `.notes.tmp`
  has already reached OneDrive, the client
  uploads the complete contents to the existing `notes.txt`, verifies the
  result and then recycles `.notes.tmp`. This preserves the destination's
  OneDrive ID. **These steps are not atomic.** An error can leave both names
  present, with the new contents already saved. Check both before retrying.
  An application requesting `RENAME_NOREPLACE` gets an error on collision.
- **Remove a file:** `rm` sends the OneDrive file to its recycle bin.
  On `--local` it removes the test file directly. An open reader keeps
  access to the previous bytes after removal or replacement; this may
  require a full download. Close writable handles on the destination first.
- **Remove an empty folder:** `rmdir` checks local edits, remote identity,
  child count and raw children before a conditional recycle. It requires
  the folder's content tag (`cTag`) because a child addition can leave the
  folder eTag unchanged. Graph omits folder content tags on OneDrive for
  Business and SharePoint, so `rmdir` returns “Operation not supported”
  there. Graph offers no atomic empty-only delete. Avoid concurrent changes
  from other devices.
- `df` reports drive quota where available. Available bytes are capped by
  local staging space. Offline mounts report the local filesystem instead.
- Unsynced edits block removal, replacement and moves of their containing
  folders. The client checks versions during each operation. It cannot
  tell which version an editor originally read when saving via a temporary
  file. Avoid editing the same file on another device at the same time.

### Nautilus and previews

With hidden files visible, a GNOME editor may briefly show a
`.goutputstream-*` file while saving. Linux sends the rename notification
when the editor puts the document in place. An X badge means Nautilus
couldn't read that name. If the row persists, refresh with **F5** and
check `status` for unsynced edits before deleting anything.

Nautilus may ask a thumbnailer to read portions of a PDF while you browse.
For example, reading only the header and trailer of a 32 MiB document
fetches two blocks (512 KiB). A thumbnailer or indexer can still read the
entire document. Use `--verbose` or `--log-file` to see `range miss`
(download) and `range hit` (disk reuse) events with offsets and byte counts.
Repeated reads inside the current open block require no new event.

### Failed uploads and conflicts

Unsynced edits stay in the state directory and take precedence over the
remote version in the mount. They are protected from eviction. Failed
uploads block further edits. **Keep the state directory** until you have checked `status`. Some
programs ignore errors returned by `close`.

Unmount before `sync` or `rescue`. Use the same profile and `--state` as the mount.

```sh
target/debug/onedrive-fuse status
target/debug/onedrive-fuse sync --folder /FuseTest
target/debug/onedrive-fuse rescue /notes.txt "$HOME/notes-recovered.txt"
```

- `editing`: a file is being edited on the mount.
- `queued`: saved locally for background upload. `sync` can also upload it.
- `pending`: upload in progress, failed or its result is uncertain. `sync` checks the
  remote version again. For a local demo, use
  `sync --local "$demo/remote"` with `--state "$demo/state"`.
- `conflict`: the server version changed or another file took the name.
- `interrupted`: a write failed or the mount stopped during an edit. The
  local copy may be partial.

Folders appear as `folder-queued`, `folder-creating`, `folder-pending`
(failed or uncertain) or `folder-conflict`. Workers request exclusive
creation. If another device already created an ordinary folder with the
exact name, the client merges the listing and keeps local edits visible.
New files still require an unused remote name.

A file, shortcut or different spelling at the folder's path blocks that
branch. Its contents stay local. Move the conflicting item on OneDrive
and run `sync` after unmounting. To abandon the local creation, first
copy out or rescue the files you need, then remove the empty pending
folders from the write-back mount, starting with the deepest. Cancelling
a pending folder leaves any remote item untouched.

Graph reads retry transient request failures up to three times. Throttled
requests honor `Retry-After` (waits over 30 seconds are left for a later
attempt). After a lost chunk response the client queries the upload session
before resending data. With remembered credentials, the Secret Service also
holds session URLs for uploads larger than one chunk. `sync --remember` can
resume a valid session for unchanged local bytes and an unchanged remote
version. Expired sessions restart. `logout` removes these URLs.

For conflicts and interrupted edits, `rescue` copies the bytes to a new local
file and removes the journal entry after the copy succeeds. The remote file
is untouched. Remount and compare the two copies before merging.

## Current limits

See the [roadmap](ROADMAP.md) for planned features and verification work.

No directory replacement, rename exchange or shared-drive shortcuts.
Inode mappings live in memory for the mount's lifetime.
Switching between online and offline access requires a remount.

### Linux metadata and interoperability

- **Links:** Graph's [driveItem](https://learn.microsoft.com/graph/api/resources/driveitem)
  has no portable POSIX symlink or hard-link type. The mount rejects link
  creation, skips shared-drive shortcuts and never interprets remote file
  contents as a link target. This keeps a remote path from directing a local
  application outside the mount. The same limits apply to local-only trees.
- **Timestamps:** The mount displays the service's `lastModifiedDateTime`.
  A full download keeps that time on the cached copy. Local-only files support
  setting modification times. Explicit remote times are unsupported: Graph's
  writable [fileSystemInfo](https://learn.microsoft.com/graph/api/resources/filesysteminfo)
  contains separate client times. Preserving those would require tracking them
  through queued saves and reconciling metadata updates with eTags. Access
  and change times currently mirror the displayed modification time.
- **Permissions:** Graph permissions govern sharing, with no mapping to Linux
  user IDs, groups or mode bits. The mount presents files as `0400` and
  directories as `0500`, adding owner write access on writable mounts.
  Changing owner or permissions is unsupported. `noexec`, `nodev` and
  `nosuid` remain enabled even for local-only trees. Tools that need links
  or executable build outputs should use a separate native working directory.

## Development

```sh
cargo test --locked
cargo test --locked --test mount -- --ignored  # exercises Linux FUSE locally
cargo test --locked --lib secret_service_profiles -- --ignored  # private D-Bus session with GNOME Keyring
cargo clippy --locked --all-targets -- -D warnings
```

To check Graph delta with an **unmounted** profile that has a remembered
sign-in, point the test at that profile's own state directory. It checks
the bound root or folder, requests a fresh cursor, then follows it. It can
refresh the keyring login. It leaves the cached cursor and OneDrive files
unchanged. Omit `ONEDRIVE_TEST_CREDENTIAL` to use the read-only sign-in.
For a SharePoint profile, also set `ONEDRIVE_TEST_DRIVE_ID` to its saved
`drive_id`. The test checks the user and library against the cache binding.

```sh
ONEDRIVE_TEST_PROFILE_STATE="$HOME/.local/state/onedrive-fuse/profiles/personal" \
ONEDRIVE_TEST_CREDENTIAL=write \
cargo test --locked --features live-tests --lib live_delta_round_trip -- --ignored
```

The implementation uses the public Graph documentation for
[listing children](https://learn.microsoft.com/en-us/graph/api/driveitem-list-children?view=graph-rest-1.0),
[downloads](https://learn.microsoft.com/en-us/graph/api/driveitem-get-content?view=graph-rest-1.0),
[moving and renaming](https://learn.microsoft.com/en-us/graph/api/driveitem-move?view=graph-rest-1.0),
[recycling files](https://learn.microsoft.com/en-us/graph/api/driveitem-delete?view=graph-rest-1.0),
[upload sessions](https://learn.microsoft.com/en-us/graph/api/driveitem-createuploadsession?view=graph-rest-1.0),
and [PUT content](https://learn.microsoft.com/en-us/graph/api/driveitem-put-content?view=graph-rest-1.0).
The [Linux sync client's architecture](https://github.com/abraunegg/onedrive/blob/master/docs/client-architecture.md)
and [Graph delta API](https://learn.microsoft.com/en-us/graph/api/driveitem-delta?view=graph-rest-1.0)
are useful references for incremental tracking. This project contains no
copied client code.
