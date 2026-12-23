# onedrive-fuse

An experimental Rust client that mounts OneDrive as a Linux filesystem. Browse a
folder without downloading its contents. Open a file to fetch it, then reuse the
local copy while its OneDrive item ID and eTag still match.

The mount is **read-only by default**. Writable mode supports new directories,
new files, and in-place edits. Try it with disposable files first. The kernel
mount has been tested with the local backend. Live Microsoft sign-in and Graph
transfers still need validation.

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
cat "$demo/remote/notes.txt"
fusermount3 -u "$demo/mnt"
wait
target/debug/onedrive-fuse --state "$demo/state" status
```

The local backend uses a trusted test directory and skips symlinks. Changes
affect that directory. Keep it separate from the mount and state directories.

## Connect to OneDrive

1. Register a public client application in Microsoft Entra. Choose account
   types including your account (personal Microsoft accounts and/or work or
   school accounts). Under **Authentication**, enable **Allow public client
   flows** for [device code sign-in](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-device-code).
2. Add Microsoft Graph **delegated** `Files.Read` permission. For uploads add
   `Files.ReadWrite`. The client requests `offline_access` to refresh tokens
   during a mount. It keeps tokens in memory and prompts again on restart.
   No client secret is needed. Some organizations block device sign-in.
3. In **App registrations → your app → Overview**, copy the **Application
   (client) ID**. For a single-tenant registration, also copy the **Directory
   (tenant) ID**. These are separate GUIDs. Create a folder called `FuseTest`
   in your OneDrive, then run:

```sh
read -rp 'Application (client) ID: ' ONEDRIVE_CLIENT_ID
export ONEDRIVE_CLIENT_ID
# Single-tenant apps only:
read -rp 'Directory (tenant) ID [common]: ' ONEDRIVE_TENANT
export ONEDRIVE_TENANT="${ONEDRIVE_TENANT:-common}"
mkdir -p "$HOME/OneDriveMount"
target/debug/onedrive-fuse mount "$HOME/OneDriveMount" --folder /FuseTest
```

`--tenant` overrides `ONEDRIVE_TENANT` for both `mount` and `sync`. The
default is `common`. If sign-in returns **AADSTS50059** or **AADSTS50194**,
use your app's Directory (tenant) ID. For **AADSTS700016**, check that the
Application (client) ID belongs to that directory. If token exchange returns
**AADSTS7000218**, check **Allow public client flows** in the app's
authentication settings.

Follow the sign-in prompt. The process stays in the foreground. From a second
terminal, inspect `$HOME/OneDriveMount` and unmount when done:

```sh
fusermount3 -u "$HOME/OneDriveMount"
```

Omit `--folder` to mount the whole default drive. Add `--write` to enable
uploads. The folder option limits what appears in the mount; the delegated
Graph permission covers the user's files. This client uses the global Microsoft
Graph endpoint and signs in independently of `abraunegg/onedrive`. Keep the
mount and state directory outside any existing sync tree.

## Cache and sync behavior

- Directory metadata is fetched in pages and refreshed on access after
  `--ttl` seconds (default 15). The kernel may cache attributes for another
  second. Remote changes become visible as you browse and reopen files.
- Opening a file downloads the whole file on a cache miss. An open file
  stays pinned. `--cache-mib` sets a soft limit (default 1024 MiB) on clean
  content. Eviction removes least recently used closed files first. Leave
  enough free space for open files, edits, and temporary downloads.
- SQLite records each cached file's path, OneDrive ID, eTag, and write state.
  A mount owns its state directory exclusively. The default is
  `~/.local/state/onedrive-fuse`. Use a unique `--state` directory per drive
  and mounted folder. It must be private (0700); its files are **unencrypted**.
- One writer per file is allowed. `fsync` and closing a writable handle
  synchronously upload changes. Nonempty files use a Graph upload session
  with sequential 3.125 MiB fragments. Empty files use a single PUT. The
  client checks the remote version before uploading and sends conditional
  headers. Avoid simultaneous writers on other devices: these checks do
  not lock the remote item for the duration of a transfer.

### Failed uploads and conflicts

Unsynced edits stay in the state directory and take precedence over the
remote version in the mount. They are protected from eviction and further
writes. **Keep the state directory** until you have checked `status`. Some
programs ignore errors returned by `close`.

Unmount before using these commands. Use the same `--state` as the mount.

```sh
target/debug/onedrive-fuse status
target/debug/onedrive-fuse sync --folder /FuseTest
target/debug/onedrive-fuse rescue /notes.txt "$HOME/notes-recovered.txt"
```

- `pending`: upload failed or its result is uncertain. `sync` checks the
  remote version again and retries from the beginning. For a local demo, use
  `sync --local "$demo/remote"` with `--state "$demo/state"`.
- `conflict`: the server version changed or another file took the name.
- `interrupted`: a write failed or the mount stopped during an edit. The
  local copy may be partial.

For conflicts and interrupted edits, `rescue` copies the bytes to a new local
file and removes the journal entry after the copy succeeds. The remote file
is untouched. Remount and compare the two copies before merging.

## Current limits

No rename, deletion, links, POSIX permission changes, timestamp preservation,
or shared-drive shortcuts. Editors that save by renaming a temporary file
may fail. Directory metadata and inode mappings live in memory for the
mount's lifetime. Browsing requires connectivity. Background delta tracking,
offline mounts, range reads and resuming interrupted upload sessions are
future work.

## Development

```sh
cargo test --locked
cargo test --locked --test mount -- --ignored  # exercises Linux FUSE locally
cargo clippy --locked --all-targets -- -D warnings
```

The implementation uses the public Graph documentation for
[listing children](https://learn.microsoft.com/en-us/graph/api/driveitem-list-children?view=graph-rest-1.0),
[downloads](https://learn.microsoft.com/en-us/graph/api/driveitem-get-content?view=graph-rest-1.0),
[upload sessions](https://learn.microsoft.com/en-us/graph/api/driveitem-createuploadsession?view=graph-rest-1.0),
and [PUT content](https://learn.microsoft.com/en-us/graph/api/driveitem-put-content?view=graph-rest-1.0).
The [Linux sync client's architecture](https://github.com/abraunegg/onedrive/blob/master/docs/client-architecture.md)
and [Graph delta API](https://learn.microsoft.com/en-us/graph/api/driveitem-delta?view=graph-rest-1.0)
are useful references for incremental tracking. This project contains no
copied client code.
