# Diagnostics and troubleshooting

Start with the profile that owns the mount. These examples use the default
profile. For a named profile, use `pilvora --profile work status`
and `pilvora@work.service`, replacing `work` with its name. If you
used a custom `--state` directory, supply the same base directory here.

## Check a running mount

```sh
pilvora status             # unsynced files and folders
pilvora status --details   # add transfers, connectivity and cache statistics
pilvora status --watch     # refresh every two seconds; Ctrl+C stops the watch
pilvora cache stats        # disk usage, pins, selected folder and last delta
```

These commands work without signing in. The journal and cache statistics
remain available after unmounting. The CLI and [desktop app](../gui/README.md)
use the private `activity.sock` in the profile's state directory for live
transfer counters. They reset at each mount.

| What you see | What to check |
| --- | --- |
| `0 unsynced file(s)` with no folder count | The local upload queue is empty. Check `Last delta (UTC)` if changes from another device are missing. |
| `0 active` uploads with unsynced items | A save may be waiting for the [upload delay](filesystem.md#background-uploads), a parent folder, or [manual recovery](recovery.md). Use `pilvora sync-now` to skip save delays. |
| `Graph: reachable` or `connection failed` | Check the connection to Microsoft. A server can be reachable and still reject a sign-in. |
| `Network: reconnecting` | The mount is waiting for an authenticated Graph check after a network interruption. See [automatic connection detection](cache.md#automatic-connection-detection). |
| `Write-back: reconnecting` | Background writes are waiting for an authenticated connection check. [Queued saves resume automatically](cache.md#connection-lost-during-write-back). Check for a sign-in warning if this persists. |
| `Authentication: …` | Check the [sign-in warning](#authentication-warnings). `Last mount attempt` means unattended sign-in failed before the mount started. |
| `Graph: no requests` | No connection result yet. An offline mount makes no Graph requests. |
| `Range reads` | Active and queued [ordinary range reads](cache.md#how-reads-use-the-cache), including disk lookups. Cancellations are counted since mount. An interrupted read can occupy a worker until its current request returns. |
| `Shared reads` | On [shared mounts](sharing.md#browsing-during-previews), active counts workers doing checks or transfers, queued counts reads waiting for a worker. Buffered hits and cancellations are totals since mount. A cancelled read can still occupy a worker until its current HTTP request returns. |
| `No live activity report` | Expected when stopped. If mounted, verify the profile and state path, then check the service. |
| Old directory contents | Refresh the file manager. Check the [polling interval and listing lifetime](cache.md#directory-refresh). |
| `Delta: last success` | `status --details` shows the last successful check in UTC, plus the current interval, a check in progress, or the delay after a failure. **Manage profiles** displays the time in your local time zone. |
| `Notifications` | `status --details` shows whether the drive's WebSocket is connected, connecting, disconnected or unavailable. Polling continues during outages. `polling only` means discovery is disabled. |
| Missing data offline | Check `cache stats` for incomplete pins. [Refresh the pin online](cache.md#pin-files-for-offline-use) before mounting offline again. |

**If an upload failed, keep the state directory.** It may contain the
only copy of an edit. See [Recover unsynced changes](recovery.md) before
changing folders, deleting anything or retrying an uncertain save.

## Authentication warnings

After sleep, the first request checks whether the access token needs
renewing. If Microsoft still returns HTTP 401, the client refreshes and
retries the authenticated request once when it can replay it safely.
`http=401 retry_auth=true` in the log shows this attempt. If it succeeds,
you can keep using the mount without signing in again.

`status --details` and `status --watch` show any remaining problem:

| Authentication | What to do |
| --- | --- |
| `refresh unavailable` | Check your connection. The next request can try again. Keep your saved sign-in. |
| `check keyring` | Unlock the desktop keyring and check that Secret Service is available. An existing session can still work with an unsaved token. The warning clears on the next successful save. |
| `sign-in required` | Close open files and stop the service or unmount. Choose **Configure profile → Sign-in options → Sign in again** with the original account, or [refresh the sign-in from a terminal](profiles.md#refresh-a-sign-in). |

If a service fails before mounting, the CLI and tray can show its last
authentication failure for up to 90 seconds after the last attempt. A
successful online mount clears it. See [how recovery works](adr/0016-auth-recovery.md).

## Check login startup

```sh
pilvora service status
journalctl --user -u pilvora@default.service -b -n 80 --no-pager
```

`service status` reports the systemd unit. `status` reports the upload
journal. A foreground mount can be healthy without an installed service.

- **No saved mountpoint or service not installed:** check the
  [profile name and configuration path](profiles.md#find-your-profile).
  Replace `default` in the unit name with the actual profile name.
- **Repeated startup failures:** check connectivity and unlock the desktop
  keyring. The service retries after 30 seconds and cannot prompt for sign-in.
  If consent expired or access changed, [refresh the sign-in](profiles.md#refresh-a-sign-in).
- **Already mounted or directory not empty:** check
  `findmnt --mountpoint "$HOME/OneDriveMount"` with your actual path. Stop an existing mount
  before restarting. Choose an empty directory; keep existing files safe.
- **FUSE unavailable:** verify `fusermount3` is on `PATH` and your regular
  user has access to `/dev/fuse`. On Debian and Ubuntu install `fuse3`.

## Collect a private log

For a foreground mount, stop any existing mount of the profile first:

```sh
pilvora --verbose --log-file "$HOME/pilvora.log" mount
```

`-v` or `--verbose` prints timestamped events to stderr. `--log-file` alone
appends events to a private file you own (mode `0600`). For a service, set
`log_file = "~/pilvora.log"` in its [profile](profiles.md#profile-settings)
and run `pilvora service restart`. Remove that setting and restart
again to stop logging. Log files do not rotate automatically.

Log timestamps ending in `Z` are UTC. To match them with service messages,
use `journalctl --user -u pilvora@default.service --utc -o short-iso`.

The file records operations, HTTP status, elapsed time, Graph error codes,
cache activity and upload outcomes. By default it excludes names, paths, HTTP bodies,
URLs and sign-in codes. Shutdown messages can include process names, PIDs
and terminal numbers. **Review output before sharing it.** Terminal output
can include a device code, file paths and Graph messages; `status` and the
systemd journal can also expose private paths. Avoid forwarding all stderr.

### Diagnose slow foreground operations

With logging enabled, look for `foreground op=` events. Each summarizes
one filesystem callback or read worker taking at least 20 ms. Times are
in milliseconds. The fields cover selected waits and may overlap, so use
`elapsed_ms` for the total. A missing field means no measured delay of
at least 1 ms in that category.

- `namespace_read_ms`, `namespace_write_ms`, `index_ms`, `inode_live_ms`,
  `inode_writer_ms`, `listing_ms` and `recheck_ms` measure lock acquisition.
- `sqlite_writer_ms`, `sqlite_reader_ms` and `sqlite_bookkeeping_ms`
  measure waits for Pilvora's connection locks. `timestamp_commit_ms`
  measures the SQLite commit and `timestamp_batch_ms` a batch reply.
- `stage_creation_ms` measures preparation of an empty write-back file.
  `install_commit_ms` measures the initial journal commit. On flush,
  `blob_sync_ms` measures the data sync, `queue_commit_ms` the SQLite
  commit and `queue_wait_ms` the wait for another caller to commit.
- `rename_source_ms` and `rename_destination_ms` identify which side
  of a rename waited for the inode writer. These overlap `inode_writer_ms`.
- `listing_fetch_ms` measures a directory request and `listing_join_ms`
  time waiting for an existing refresh. `queued_rename_ms` and
  `queued_timestamp_ms` indicate a dependency on earlier work.

To include basenames for one diagnostic session, set
`PILVORA_LOG_FILENAMES=1` when starting the mount. For a systemd user
service with logging already enabled, restart when safe to unmount.
The following temporarily sets the variable for new user services.

```sh
systemctl --user set-environment PILVORA_LOG_FILENAMES=1
pilvora service restart
systemctl --user unset-environment PILVORA_LOG_FILENAMES
```

The running process keeps the setting until its next restart. Restart
again after testing to stop recording names. Slow operations can include
`name=` and renames can include `to=`. Parent paths are omitted. Filenames
can reveal private information and remain in the log after the restart.

### Read the log

- `operation=check_new_upload http=404` with `result=absent expected=true`
  means the name was free. The client checks for an existing item before
  creating a file. Look for `upload committed` and confirm with `status`.
- `itemNotFound` on an **existing** file can mean another device moved or
  deleted it. Check [the journal](recovery.md#read-the-journal).
- `operation=check_folder ctag=missing retry_by_id=true` means Pilvora is
  requesting the folder metadata again by ID. A final `ctag=missing` means
  OneDrive omitted the content tag. `ctag=malformed` means the tag could
  not safely guard deletion. Neither event records the tag or folder name.
  `recycle_with_etag=true` means Pilvora used the Personal fallback and
  attempted to recycle the folder with its eTag after an empty listing.
- Compare `upload versions stage=check_upload` events for the same `item`
  before and after a lock. `expected_etag` is the saved base version;
  `etag` and `ctag` describe the remote item and its content. With
  `same_item=true`, a changed eTag with the same known cTag and size
  suggests a metadata-only update. `unknown` means the comparison is
  inconclusive. These fingerprints change when the client restarts.
  `stage=check_commit` records the final check inside an upload session.
- `operation=upload_chunk http=423` means OneDrive refused the data because
  the file was locked. A successful `create_upload_session` only means the
  session opened. `write-back locked retry_delay_s=…` shows the delay until
  the next [version-checked attempt](adr/0007-locked-uploads.md).
  After a refused chunk, `operation=cancel_upload_session http=204` confirms
  OneDrive discarded the temporary upload session. The local save stays
  locked for retry even if cancellation fails. This doesn't release an
  editor's lock or delete the online file.
- `write-back folder queued` records a local creation. `write-back folder
  committed` means the remote parent is ready for its children. A folder
  conflict blocks that branch.
- `write-back move queued` means the new location is visible locally.
  `write-back move committed` confirms the remote move. `rename waiting
  for destination folder` identifies a synchronous move.
- `move parent verification reused` means a worker skipped a destination
  lookup. `operation=move_parent http=304` means Graph confirmed that the
  folder eTag still matches. Each file still has its own `check_path` and
  `rename` requests.
- `range miss` means a download; `range hit` means disk reuse. The events
  include offsets and byte counts. Repeated reads inside the current open
  block need no new event.

## Moving into a new folder

In write-back mode a new directory appears immediately. Ordinary file
moves into it queue locally. `status` counts each move as one unsynced file
and shows the source and destination. A server-side move uses metadata
requests, so the byte counters can stay at zero. Nautilus previews, downloading
a copy for conflict recovery and explicitly replacing a file can transfer data.
For `move-conflict`, [review the versions](recovery.md#review-file-conflicts).

Older clients can return `filesystem error errno=16` (“Device or resource
busy”) between `write-back folder queued` and `write-back folder committed`.
The same error can indicate an open handle, a pending move or unresolved edits.

If a move fails or Nautilus shows an unexpected file icon, press **F5**.
Check the original and destination folders, then run `pilvora status`.
An empty upload queue alone cannot confirm that a move succeeded. If the
original is still in place and the destination is empty, retry the move
after the folder commits. If both copies exist, compare them before deleting
anything. For `folder-conflict`, follow [folder recovery](recovery.md#resolve-a-folder-collision).

## Nautilus and previews

With hidden files visible, an editor may briefly show `.goutputstream-*`
while saving. Linux sends a rename notification when the document goes into
place. An X badge means Nautilus could not read that name. If the row
persists, press **F5** and check `status` before deleting anything.

Thumbnailers and indexers can read files as you browse. Reading four bytes
at each end of a 32 MiB PDF fetches a 16 KiB header and a 256 KiB final
block on a cold cache. A thumbnailer can also read the entire document.
See [how reads use the cache](cache.md#how-reads-use-the-cache) and use
the range events above to see what was fetched.

## Slow or disconnected unmounts

Close files and file manager tabs and run `cd ~` in shells inside the mount.
Use `pilvora service stop` for a service, or Ctrl+C in a foreground
mount. SIGTERM and SIGHUP also request graceful shutdown.

In **Manage profiles** or the tray, **Stop service** and **Restart service**
show a progress window if the command is still running after a short delay.
It checks every two seconds for processes with an open file, directory or
working directory on that mount. Each entry shows the process name, PID
and terminal when available. No filenames or command lines are shown.
The check covers only your own processes visible through `/proc`.
An empty list can also mean the service is finishing saves or uploads.
The window closes when the service command finishes.

If `localsearch-ext` keeps opening files, GNOME may be extracting document
text. On systems running `localsearch-3.service`, check that the service is
active, temporarily stop it with `systemctl --user stop localsearch-3.service`,
then retry a normal unmount after your saves finish. Restart it with
`systemctl --user start localsearch-3.service` even if unmounting fails.
This pauses search indexing across your desktop. For future mounts, see
[background search indexing](profiles.md#background-search-indexing).

- **Waiting for FUSE to disconnect:** Linux can detach a mount while a
  process still holds a directory or file open. After two seconds and then
  every ten seconds the client reports progress. When possible it uses
  `/proc` to name your processes holding the mount. Release those handles;
  the client will finish automatically. Ctrl+C again requests an update.
- **Still shutting down:** the client is finishing saves and stopping background
  tasks. Ordinary background directory refreshes stop between pages.
  Requests already in progress, including retries, and refreshes of shared
  folders can still take time to finish.
  Conflicts stay saved locally and do not require a decision before exit.
  The log shows `directory listing continuing request=…` for additional
  requests in a listing and reports when an active background refresh stops.
  Wait for the final counts on stderr or in the log, then check
  `pilvora status`. Follow the
  [recovery guide](recovery.md) if any files or folders remain.
- **Transport endpoint is not connected (107):** after a crash or `SIGKILL`,
  start the same mount at the same directory. The client checks
  `/proc/self/mountinfo` and detaches only a disconnected `pilvora`
  mount owned by your user at that exact path. It refuses to mount over
  active or unrelated filesystems. Reopen tabs or shells pointing at the
  disconnected mount.

## Microsoft sign-in errors

Check the [app registration and tenant](setup.md#register-a-microsoft-application)
first. `authorization_pending` is expected while you complete device sign-in.

| Message | Action |
| --- | --- |
| Browser says `invalid_request` and asks for `redirect_uri` after entering a device code | Select **Back**, then **Sign in** or **Continue** to get a fresh code. Open the exact page shown beside it, in a private browser window if needed. For a personal account on `common`, the wizard also offers `www.microsoft.com/link` when Microsoft returns the general device page. Device-code sign-in needs no redirect URI. |
| `State belongs to another account or drive` or a different OneDrive ID | Keep the cache. Check the profile, then use **Configure profile → Sign-in options → Sign in again** with the original account. The same email address can open a personal or work account. The wizard uses the personal picker for recognized personal drives on `common`. For a different drive, use **Add profile**. |
| `AADSTS50011` with optional browser sign-in | Register [the desktop callback](setup.md#optional-browser-sign-in) as `http://localhost` for the same application ID. Select **Back** and retry. |
| The browser cannot connect to `localhost` | Keep the sign-in window open, use a browser on the same computer, and complete sign-in within five minutes. Select **Back** and start again if the listener closed. To use a device code, clear the browser option first. |
| Tenant does not have a SPO license | Graph looked for a work OneDrive without SharePoint Online. For a personal account, use a registration that accepts personal accounts and try tenant `consumers`. |
| `AADSTS50059` or `AADSTS50194` | A single-tenant app needs its Directory (tenant) ID. |
| `AADSTS700016` | Check the Application (client) ID and supported account types. |
| `AADSTS7000218` | Enable **Allow public client flows** under **Authentication**. |
| `AADSTS9002332` | Microsoft treated the registration as work-only. Check `signInAudience` and the client ID. For a combined registration, start a fresh sign-in with tenant `common` and select **Personal account**. A private browser window can help. |

For **Property api.requestedAccessTokenVersion is invalid**, go to **Entra →
App registrations → your app → Manifest**. For an app supporting both account
types, set `requestedAccessTokenVersion` inside `api` to the number `2` and
top-level `signInAudience` to `"AzureADandPersonalMicrosoftAccount"`. Save
both changes together. See the [Microsoft manifest reference](https://learn.microsoft.com/en-us/entra/identity-platform/reference-app-manifest#requestedaccesstokenversion-attribute).

[Back to the README](../README.md)
