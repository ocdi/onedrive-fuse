# Caching and offline access

Browsing a directory fetches metadata. Opening a file read-only fetches
no content until something reads it. A preview can download a small part
of a document; pinning downloads the whole file for offline use.

The examples use the default profile. For a named profile, include
`--profile NAME` before the command. See [profiles and storage paths](profiles.md).

## Disk space and eviction

Run `pilvora cache stats` at any time to see cached full files and
byte ranges, visited directories, available staging space, pins and
local-only paths. While mounted, use [OneDrive → Free up space](nautilus.md#right-click-menu)
to check selected versions online before releasing local copies.

To inspect downloads with or without a running mount, use
`pilvora cache list` or narrow it to `pilvora cache list /Documents`.
Paths are relative to the last mounted folder. For example:

```text
full         2.3 MiB                  "/Documents/budget.pdf"
partial      16.0 KiB / 80.0 MiB      "/Documents/film.mp4"
queued       84 B                     "/Documents/notes.txt"
```

`full` means a complete cached file. `partial` shows downloaded bytes
versus the online size recorded at download. `ranges` means all bytes are
covered by separate chunks or the original size is unknown. A path can
have both a full copy and preview ranges. Other labels are [write journal
states](recovery.md). This is a local inventory, not a freshness check.
It skips online-only entries and does not download files or change eviction
priority. Use `cache stats` for pins and separate local-only directories.
To compare cached copies with OneDrive, run
[`pilvora verify /Documents`](recovery.md#verify-a-file-or-folder).

For a whole-cache cleanup, **unmount first**, then run:

```sh
pilvora cache clear
```

This command and automatic eviction rely on the local journal without a
fresh online check. The command removes clean, unpinned content. It preserves directory metadata,
pinned files, unsynced changes, cached data for pending moves and local-only
directories. A [move conflict](recovery.md#review-file-conflicts) can require
space for a full copy even when the clean cache limit is zero.

## Local disk space

New profiles aim to keep **10% free** on the filesystem holding the cache.
The target is based on total local capacity and space available to your
user. It does not refer to your OneDrive quota. The clean cache can grow
beyond 1 GiB while space is available.

Choose **Keep disk free (%)** or **Fixed limit (MiB)** in the setup wizard.
In your [profile](profiles.md#profile-settings), `cache_free_percent = 15`
overrides `cache_mib`. Remove the percentage to restore the fixed limit.
Existing profiles without a percentage retain their fixed limit (default
1024 MiB). To override the policy for one mount, use one of:

```sh
pilvora mount --cache-free-percent 15
pilvora mount --cache-mib 1024
```

The client removes least recently used preview ranges and closed clean
files first. Pins, open full copies, pending moves and unsynced edits are
protected. Readers can keep the current range until the next read or close.
When there is no room for more cache data, previews can use memory (up to
32 MiB of retained windows per mount) and offline downloads pause. If an
update to a pinned file no longer fits, **Sync status** warns that offline copies
may be out of date until refresh succeeds. Check **Sync status** or
`pilvora status --details`. See [pin retries](#pin-files-for-offline-use).

Saves can use space below the target. The client aims to leave **64 MiB**
for journal and recovery work, plus 16 MiB for saves before admitting more
cache data, even with a fixed limit. On small volumes those amounts are
capped at 1/16 and 1/64 of capacity. When a write is refused, free space
outside the state directory, check `status` and [recover any interrupted
edits](recovery.md) before retrying. A failed write can leave a partial
working file. It must not be uploaded as a successful save.

These are space checks, not a dedicated disk allocation. Active transfers
in one mount share a budget. Other profiles, applications, quotas, filesystem
overhead and in-flight operations can still exhaust space. Keep backups.

The state directory defaults to `~/.local/state/pilvora/profiles/NAME`. Each mount
needs exclusive access to its own state. SQLite records paths, OneDrive
IDs, eTags and write states. The directory must be private (`0700`).
**Cached contents and the journal are unencrypted.** Keep them on reliable
local storage. Never delete the state directory to clear the cache: it can
hold your only copy of unsynced edits or local-only files.

## Pin files for offline use

Use **OneDrive → Always keep on this device** in Nautilus while mounted.
For the CLI, stop the mount and resolve outstanding edits in the target
tree. Paths start at the mounted folder. To prepare `/Documents` while online:

```sh
pilvora cache pin /Documents
pilvora cache stats
```

Pinning a folder recursively downloads complete files and protects them from
eviction. Pinning `/` can download the entire selection even if it exceeds
a fixed cache limit. **Manage profiles → Sync status…** shows initial download progress
and incomplete selections. The mounted client downloads up to two files at
once, with one large file (1 MiB or more) at a time. It continues past busy
files and protects each completed copy immediately.

With [delta polling](#directory-refresh) enabled on an online Graph mount,
incomplete pins in the selected folder resume automatically, including
after remounting. Existing matching files are reused. Without polling:

- For a Dolphin request, select the original item in **Dolphin** and choose
  **Always keep on this device** again, even if a green check is visible.
  Nautilus and `cache pin` cannot resume a request tied to an item ID.
- For a path-only request from Nautilus or the CLI, retry **Always keep on
  this device** in Nautilus or repeat `cache pin` while unmounted.

An interrupted Dolphin download stays associated with the original item.
If another item takes its place, restore the original at that path to resume.
To cancel the saved request instead, unmount and run `pilvora cache
unpin /Documents` with the request's path relative to the selected folder.
You can then pin the replacement separately.

### Automatic refresh

With delta polling enabled, a remote change queues an immediate background
download for an unpinned file if it is open for reading, was read in full
in the last 10 minutes on this mount, or has a complete cached copy.
Complete sets of cached chunks count. A partial preview alone does not.
These copies remain eligible for normal eviction.

A metadata change can update the eTag without changing the file contents.
For a closed, clean file with the same item ID and size, the client can
reuse the complete local copy when the content tag and recorded checksums
agree. If that evidence is missing, the client can check the local bytes
against OneDrive's SHA-1 and any accompanying QuickXorHash. A QuickXorHash
alone is insufficient. These local checks can restore **Fully downloaded**
even for large videos. They leave unsynced edits and partial downloads alone.

The default limit is **5 MiB per updated file**. Set `cache_refresh_mib = 10`
in the profile or use `pilvora mount --cache-refresh-mib 10` to raise
it to 10 MiB. Set it to `0` to disable automatic refresh of unpinned files.
The fixed cache limit also applies. Refresh is best effort: when space is
tight, the mount can skip an update to avoid evicting chunks needed by an
open reader. If a save needs disk space, the mount discards staged automatic
updates before evicting cached files. Skipped updates and larger files remain
available on demand. When a pin update comes due, the mount finishes the
current download and handles pins before continuing the automatic refresh.

An open reader keeps its original view. The mount stages the update and
checks it again when the last handle closes. It skips active writers and
unsynced edits. An app holding data in memory still needs to reload or
merge changes before saving.

Completed pins refresh automatically regardless of this size limit.
The first successful check schedules
a catch-up pass. After that, changes are grouped into one-minute batches.
The worker checks affected directories and downloads new or changed files
one at a time, including new files inside pinned folders. It skips matching
copies. Pins follow paths
within the selected mount.

A cloud icon can appear while the latest version is waiting to download.
If an app reads a changed file before the next refresh, the first read
downloads the full version for offline use, even for a small request.
This applies to completed file and folder pins. If the full copy won't
fit, the app can still read chunks while the offline copy waits for space.
Open files, unsynced edits and failed downloads are deferred for a later
batch, normally after five minutes. Close files and resolve any outstanding
edits to allow refresh. `downloaded` in `cache stats` records completion of
the original pin. Before going offline, check the solid green emblem in
Nautilus or repeat `cache pin` while online to verify the latest contents.

After unmounting, `pilvora cache unpin /Documents` makes those files
eligible for eviction again.

## Work offline and reconnect

### Automatic connection detection

Each online mount watches NetworkManager on the system bus when available.
If the network goes down, **Sync status** shows **Reconnecting**. Connection
errors and timeouts on ordinary Microsoft requests also trigger this mode,
including on systems without NetworkManager. A permission denial, a throttle
or a failed preview alone does not take the mount offline.

While reconnecting, the mount pauses change polling, background directory
and pin refreshes, and uploads. Read-only mounts can use cached listings
and file data too. Missing data still needs a connection. Mounts with shared
shortcuts retain their online checks. New sign-ins and initial mount setup
still require network access.

When NetworkManager reports a connection, the client checks the mounted
folder with an authenticated Graph request before resuming. Failed checks
back off from 2 seconds to 1 minute and respect Microsoft's retry delays.
While NetworkManager reports no connection the client checks once a minute
in case another network interface is available. No remount is needed.

### Connection lost during write-back

On an online `--write --write-back` mount, a temporary connection failure
before an upload can commit leaves the file queued. **Sync status** shows
**Reconnecting**. The mount pauses new background writes and checks the
connection with one authenticated read at a time. Checks back off from
2 seconds to 1 minute, or longer when Microsoft requests it.
If **Reconnecting** persists after network access returns, check for a
sign-in warning and confirm you can still open the mounted folder online.
The client keeps checking if the folder is missing or access was revoked.

You can keep editing queued files. Ordinary mounts can also use previously
listed folders and complete cached files while reconnecting. Unlisted folders
remain unavailable during the pause, even for a write throttle. Uncached data,
shared shortcuts and operations that require an online check still need
connectivity. With shared shortcuts enabled, the reconnect fallback is disabled
for the entire mount, so even cached personal files may need an online check.
Wait for reconnection before creating folders or adding new
files under an unconfirmed folder. After a successful check, the client uploads the latest saved
revision, checking for competing edits first. No remount is required.
New files in cached subfolders retain the observed folder ID. If another
device replaces the folder at the same path, the upload stops with a
conflict. A failed creation without a recorded parent ID may require manual
recovery.

An uncertain final response, denied access, or an operation already in
flight can still require [manual recovery](recovery.md#read-the-journal).
The client does not automatically repeat an uncertain final upload, move
or delete. Check `pilvora status --details` before assuming a save
has reached OneDrive.

### Start explicitly offline

Browse or pin the root online at least once. Stop the online mount before
using one of the following commands:

```sh
pilvora mount --offline
```

Offline mounts reopen the last selected folder, make no Graph requests and
default to read-only even for writable profiles. Missing directories and
uncached byte ranges return a network error. To allow local saves instead:

```sh
pilvora mount --offline --write --write-back
```

You can edit cached files, create files and directory trees under known
directories, and save via temporary files. Offline write-back can queue
[deletes](filesystem.md#remove-files-and-folders) of closed, unmodified
files and empty folders with cached listings. Moving existing remote items
and deleting files with pending edits require connectivity.

When back online, unmount and run `pilvora sync` followed by
`pilvora status`, or start an online write-back mount. The client
checks the remote versions before upload. [Resolve any conflicts](recovery.md)
before changing the mounted folder. A mount started with `--offline`
remains offline until unmounted.

## Changing the mounted folder

One profile can switch between folders and the whole drive. For example,
`/notes.txt` inside a `/Projects` mount uses the cache key
`/Projects/notes.txt`. Mount the root and the file appears at
`/Projects/notes.txt` with its cached bytes, ranges and pins. The client
still checks the item ID and eTag. Newly visible directories load on demand.

1. Unmount and run `pilvora status`. [Sync or rescue](recovery.md)
   outstanding changes using the previous selection. The client refuses
   to switch with unsynced files or folders, including empty folders.
2. While online, run `pilvora mount --folder /` for the whole drive,
   or `pilvora mount --folder /Projects` for a subfolder. To make
   the choice permanent, change `folder` in the profile. If the previous
   selection came only from a CLI option, omit it to restore the default.
3. `cache stats` shows the last selected folder and drive-relative pins.
   `status`, `rescue` and `cache unpin` use paths relative to the selection.

On first online use of an older subfolder cache, the client resolves the
stored folder ID and its ancestors through Graph. A SQLite transaction
converts old keys, including local-only paths, without moving file contents.
If verification fails, the client stops. Preserve the old state for
recovery and use a new profile if the original folder is unavailable.

## Local-only directories

Open **Configure profile → Storage and startup → Local-only directories**
or edit the [profile](profiles.md#profile-settings) and remount.
No directories are excluded by default. Combine any of these options:

```toml
developer_compatibility = true
local_only = ["build", "scratch"]
ignore_file = "~/projects/example/.gitignore"
```

**Developer compatibility** adds `.git`, `node_modules`, `.venv`, `__pycache__`
and `target` at any depth. Turning it off preserves custom names, including
any that overlap the preset, and the ignore file. Back up local Git history
separately. Upgrade the client and login service before enabling the preset.
For a single mount, use `pilvora mount --developer-compatibility`.

`local_only` matches directory names at any depth. `ignore_file` reads one
trusted local file with Git ignore syntax at startup. Rules are relative to
the mount root. Remote files never supply rules. These settings apply only
when creating a directory; a pattern such as `*.log` will not exclude
individual files. The whole tree under a matched directory stays local.

Preview new paths without signing in. End directory paths with `/`:

```sh
pilvora preview /app/target/ /app/target/test /app/src/main.rs
```

Existing OneDrive directories keep syncing. Existing local-only directories
stay local even after you remove a rule. Their contents live under
`local-only/` in the profile's state directory and have **no cloud backup**.
Use `cache stats` to find and back up the actual directories.

Local-only roots and their ancestors cannot be renamed through the mount.
Crossing the boundary requires a copy; some tools automatically copy and
delete after a cross-device rename error. A later OneDrive item at the same
path is hidden until the local directory is removed. If a remote parent
moves or disappears, the local tree remains at the path shown by `cache stats`.

## Directory refresh

The client saves complete directory listings in SQLite.
With the default settings, browsing and counting entries in a previously
listed folder use this local copy immediately, even after a remount.
The count can be briefly out of date.

With delta tracking enabled, one background worker warms the mount root
and its immediate folders, spacing idle listings about a second apart.
Listing a directory gives its children priority over idle work. Rapid scans
such as file-manager item counts replace earlier lookahead requests. The
queue holds up to 128 folders. Child requests require a parent verified
during this mount within the configured `ttl` (capped at 30 seconds).
Large folders can therefore have children that still need a first request.
Graph lists children by folder ID and checks the path before caching the
result. Prefetching only reads metadata, skips shared shortcut targets,
and never recursively expands a prefetched child.

Speculative requests yield between pages when write-back reconnects.
If Graph provides a `Retry-After` deadline, the background listing queue
honors it across folders. Without a server deadline, a temporary prefetch
failure delays further speculation while requested refreshes can proceed.

An uncached folder or a folder known to have been replaced waits for
Microsoft. Opening file contents and changing files use stricter checks.

Graph mounts check for changes at startup. After a successful check, the
mount asks Graph for the selected drive's [Socket.IO endpoint](https://learn.microsoft.com/graph/api/subscriptions-socketio?view=graph-rest-1.0).
Microsoft lists delegated `Files.Read` as the minimum for personal and work
or school accounts. The mount uses the existing login and requests no new
permissions. Only an outbound secure WebSocket is needed.

Notifications trigger a delta check. Bursts share a pending check, with at
least one second between completion and the next check. The worker also
checks on connection, disconnection and resume. To catch missed events, a
connected mount checks every 30 times the base interval (15 minutes by
default). That gives four scheduled checks per idle hour instead of twelve,
excluding startup, discovery, reconnects and retries.

Use `status --details` to see the connection state. If discovery is refused
or the connection fails, the mount uses adaptive polling. Temporary failures
retry discovery after 5 seconds, doubling up to 5 minutes. Set `polling_only = true`
or pass `mount --polling-only` to skip discovery. Offline and local mounts,
`ttl = 0` and `delta_interval = 0` disable notifications.

During adaptive polling, the worker adjusts its wait based on the last FUSE
request. `delta_interval` or `--delta-interval` sets the base in seconds
(default 30).

| Time since last request | Default wait | Wait for a custom base |
| --- | --- | --- |
| Under 30 seconds | 5 seconds | Base / 6, at least 1 second |
| 30 seconds to 2 minutes | 15 seconds | Base / 2, at least 1 second |
| 2 to 5 minutes | 30 seconds | Base |
| 5 minutes or more, or no requests yet | 5 minutes | Base × 10 |

When activity resumes, the worker checks immediately if the active wait
has elapsed since the last completed check. Otherwise it waits only the
remaining time. Requests never wait for this check, and a burst of requests
cannot start overlapping checks. Background programs that access the mount
also count as activity. After failures, retries back off from at least
30 seconds to 5 minutes (or the base if longer). Filesystem activity respects this
backoff and longer `Retry-After` delays from Graph.

The first poll obtains a
`token=latest` baseline. Later polls follow the drive-wide Graph delta
feed, even for a subfolder mount. The client applies unambiguous file
additions, updates and deletions directly to complete listings. Partial
changes, folder moves and older delta cursors that supply fewer fields
can require a fresh listing. Delta links stay in the private database.

OneDrive can report the drive root alongside an individual change. The
client checks the root listing and processes each changed item, preserving
unrelated folder listings and their availability badges. A new delta
baseline or deletion of the drive root still expires all listings.
Already stale folders are checked as you browse them or as pins refresh;
the client doesn't crawl the drive to rebuild badges.

While polling is healthy, unchanged listings are due for a background
check on access after an hour or a longer `ttl`. If polling fails, `ttl`
(default 15 seconds) sets that interval. A failed refresh leaves the
last usable listing visible; later visits can retry. Linux receives cache
invalidations and Files updates emblems through the status extension.
An open window may still need **Ctrl+R** to display new or removed names.
Each directory scan keeps the same entries until it finishes or rewinds.

With `delta_interval = 0` or `--local`, expired listings refresh synchronously
on access. `ttl = 0` bypasses listing reuse and disables polling. Linux
can cache attributes for another second.

With [shared shortcuts](sharing.md) enabled, ordinary subfolders also
benefit from delta tracking. The mount root and folders containing shortcuts
use the configured TTL capped at 30 seconds. This keeps checking for name
collisions and removed links. Each incoming destination can have its own
folder-scoped delta cursor and separate private listing cache. [Shared
listings](sharing.md#browsing-during-previews) are due for a check on
access after at most 15 seconds. Cached listings remain available during
background checks, even after a long pause and inside shared subfolders.
Older ordinary snapshots without shortcut information show ordinary
entries while the mount checks for shortcuts.
See [the caching decision](adr/0012-cache-first-browsing.md).

For large directories the client asks Graph for up to 999 items per page
and follows Microsoft's continuation links. A server can return fewer
items or reject the larger page size, in which case the client can use
the default page size. The mount publishes the listing after the last page.

## How reads use the cache

Six workers handle ordinary range reads, leaving FUSE threads available for
directory counts, lookups and interrupts. Complete files and bytes in the
current open window bypass the queue. The queue holds up to 128 requests
and returns `EAGAIN` if full. Interrupted requests are dropped from the
queue. A worker checks for cancellation between network requests; closing
a tab does not guarantee Linux interrupts a preview.

For [completed pins](#automatic-refresh) the first read requests the whole
file. For unpinned videos, choose **Video downloads** in profile settings
or set [`video_downloads`](profiles.md) before mounting:

- **Conservative** fetches ranges with limited read-ahead for all readers,
  including players. Seeking can take more network requests.
- **Balanced** (default) uses ranges for recognized thumbnailers and
  downloads the whole video for other readers, including VLC.
- **Aggressive** downloads the whole video even for thumbnail generation.

Opening a file without reading downloads nothing. With full downloads,
the first nonempty read waits for a complete local copy, even if it asks
for only a few bytes at the end. Uncached videos use one content download;
partially cached videos reuse verified ranges and download the gaps.
The copy remains eligible for eviction.

This applies to `.mp4`, `.m4v`, `.mov`, `.mts`, `.m2ts`, `.mkv`, `.avi`,
`.webm`, `.mpeg`, `.mpg`, `.wmv`, `.3gp`, `.flv` and `.vob` (case insensitive),
including [shared files](sharing.md) with buffering enabled. A zero cache
limit, an oversized file or insufficient staging space keeps range reads.

Balanced recognizes `gst-video-thumbnailer`, `totem-video-thumbnailer`
and `ffmpegthumbnailer`. A later player read still fetches the missing bytes, even if
the player asks for the same header. The mount checks the executable name
through `/proc` using the FUSE request's PID. An unknown or inaccessible
executable gets a full download in Balanced mode. Multiple range reads
can still transfer the entire file. These modes do not cap network speed.

For other on-demand reads, the first request determines how much
data the mount fetches:

- For files **under 512 KiB**, a read at byte zero normally fetches the
  whole file. This saves another round trip when a preview needs the end
  of a document. A positive cache limit smaller than the file disables
  this shortcut.
- For larger files, a request for up to **16 KiB** at byte zero fetches
  just the first 16 KiB. This limits traffic from file-type checks.
- Other reads start with a 256 KiB aligned block and can cover a request
  crossing a block boundary. Sequential reads grow to 4 MiB and include
  a final tail of up to 256 KiB when it fits within that maximum.

The mount [skips bytes already cached](adr/0005-adaptive-reads.md).
Graph ranges are checked for the requested offsets, total size and version. If the
server ignores a partial request, the read fails to avoid an unexpected
full download. [Range logs](diagnostics.md#read-the-log) show which reads
used the network.

Opening an existing file for writing needs a complete copy. If only preview
ranges are cached, the client downloads the whole version again unless the
application truncates it to zero on open.

[Back to the README](../README.md)
