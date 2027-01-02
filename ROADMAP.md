# Pilvora roadmap

Keep personal, work and SharePoint libraries separate. Fetch file contents
on demand and preserve unsynced changes through crashes, conflicts and cache
maintenance.

## Next priorities

1. Verify OneDrive for Business and SharePoint transfers with pre-authentication
   disabled before Microsoft starts retiring the affected URLs on April 1,
   2027. Use a disposable tenant to check range reads, upload sessions, delta,
   competing edits and revoked access. Reuse the same fixtures to verify that
   editor saves preserve item identity, version history and sharing.
   [Tenant verification](https://github.com/ocdi/pilvora/issues/10) ·
   [Editor saves](https://github.com/ocdi/pilvora/issues/35) ·
   [Sharing permissions](https://github.com/ocdi/pilvora/issues/4) ·
   [Microsoft's timeline](https://devblogs.microsoft.com/microsoft365dev/pre-authenticated-tempauth-urls-are-retiring-move-to-microsoft-entra-id-tokens-before-april-1-2027/)
2. Test disk exhaustion and interrupted cache upgrades in disposable local
   fixtures. Verify that queued edits, conflict copies, pinned files and
   local-only data survive. [Cache recovery tests](https://github.com/ocdi/pilvora/issues/38)
3. Publish the existing benchmark and compatibility guides and verify their
   public routes. Follow up on the extra original-file read at 192 px in
   Dolphin and compare live Baloo indexing with GNOME LocalSearch.
   [Website publication](https://github.com/ocdi/pilvora/issues/41) ·
   [Desktop reads](https://github.com/ocdi/pilvora/issues/39)

## v0.2.0

1. [x] Show live status emblems and an optional OneDrive column in
   [Nautilus](docs/nautilus.md) ([ADR 0001](docs/adr/0001-nautilus-status.md)).
2. [x] Add **Always keep on this device**, **Unpin**, **Free up space**,
   **View online** and **Resolve conflicts…** to the [Nautilus menu](docs/nautilus.md#right-click-menu).
   [Verify each version online before freeing space](docs/adr/0006-nautilus-actions.md).
3. [x] [Review conflicts](docs/recovery.md#review-file-conflicts) in either
   direction and retry write-back uploads refused by an online lock.
4. [x] [Adapt Graph polling to filesystem activity](docs/cache.md#directory-refresh),
   show the check interval in **Manage profiles** and refresh completed offline pins in batches.

## v0.3.0

1. [x] Prototype [read-only shared shortcuts](docs/sharing.md) with protected `.shared-dest`
   targets ([ADR 0002](docs/adr/0002-shared-shortcuts.md)). Show the
   destination and access in Properties.
2. [x] Support [online shared edits](docs/adr/0013-shared-writes.md) with
   owner and version checks, protected shortcuts and local recovery.
3. [x] Cache visited listings and check [folder-scoped delta](docs/adr/0015-shared-delta.md)
   for supported destinations.
4. [x] [Browse cached folders](docs/cache.md#directory-refresh) during
   background checks and [preview downloads](docs/adr/0014-preview-navigation.md).
5. [x] Add [browser sign-in](docs/setup.md#optional-browser-sign-in),
   [service updates](docs/profiles.md#upgrade-an-installed-service) and
   an option to [skip GNOME Trash](docs/filesystem.md#skip-gnome-trash).

## v0.4.0

1. [x] [Queue write-back deletions](docs/adr/0017-queued-deletes.md),
   restore affected branches on conflicts and show pending operations and
   cancellation advice in **Manage profiles → Sync status…**.
2. [x] Add **Recycle folder…** and **View Recycle Bin** to the
   [Nautilus menu](docs/nautilus.md#right-click-menu) and a Skip Trash
   default for new profiles.
3. [x] [Renew tokens after suspend](docs/adr/0016-auth-recovery.md),
   report sign-in failures and show service startup progress in **Manage profiles**.
4. [x] Update the tray and Nautilus extension with `./update.sh` and
   restart a running tray without closing Files.

## v0.5.0

1. [x] [Verify cached files against OneDrive](docs/recovery.md#verify-a-file-or-folder)
   without syncing. Check supported checksums on full transfers.
2. [x] [Manage sharing](docs/sharing.md#inspect-and-add-access) in GNOME Files
   and the CLI, including invitations, links and individual direct access.
3. [x] Use [WebSocket notifications](docs/cache.md#directory-refresh) to
   trigger change checks and fall back to polling when needed.
4. [x] [Reserve local space for saves](docs/cache.md#local-disk-space),
   warn about low disk space and resume interrupted offline downloads.
5. [x] List cached files with `cache list` and preserve file modification
   times for GNOME Files copies and queued uploads. In a shell, use
   `cp --preserve=timestamps`.

## v0.6.0 (beta)

1. [x] Simplify first-run setup with the [Pilvora application](docs/setup.md)
   and default new profiles to write-back. Preserve existing profiles'
   access modes and custom registrations.
2. [x] [Resume queued saves](docs/cache.md#connection-lost-during-write-back)
   after temporary connection failures.
3. [x] [Batch repeated saves](docs/filesystem.md#background-uploads) during
   editing and let users skip the delay with `pilvora sync-now`.
4. [x] Show availability and manage offline files in [KDE Dolphin](docs/dolphin.md)
   with optional plugins built from source.

## v0.7.0 (beta)

1. [x] Show download progress, cancel individual transfers and choose how much
   of a video to download before playback.
2. [x] Reopen ordinary pinned files offline, reduce requests for small shared
   files and verify shared copies online before reusing them after a remount.
3. [x] Retry queued uploads after an online lock clears and upload completed
   ONLYOFFICE DOCX saves while the document stays open.
4. [x] Edit saved profiles in tray settings and review changes before restarting
   a mount. [Release notes](https://github.com/ocdi/pilvora/blob/v0.7.0/docs/release-notes.md)

## v0.8.0 (beta)

1. [x] Rename the package, command and desktop app to Pilvora. Document the
   [manual migration](docs/release-notes.md#moving-from-onedrive-fuse).
2. [x] Resume large uploads after a crash when the saved session still matches.
   Reuse verified cached files after metadata-only changes.
3. [x] Remove stopped profiles after checking for pending changes, conflicts and
   local-only data.

## v0.9.0 (beta)

- [x] Choose a default from named profiles and see combined sync activity with
  move details. [Default profile](https://github.com/ocdi/pilvora/pull/85) ·
  [Sync activity](https://github.com/ocdi/pilvora/pull/86)
- [x] Mount shared folders from links, configure local-only developer folders
  and reduce delays during saves and renames.
  [Shared links](https://github.com/ocdi/pilvora/pull/84) ·
  [Local-only settings](https://github.com/ocdi/pilvora/pull/87) ·
  [Save and rename latency](https://github.com/ocdi/pilvora/pull/88)
- [x] Preserve pending folder edits across renames and listing refreshes.
  Recycle empty OneDrive Personal folders when Graph omits the content tag.
  [Folder edits](https://github.com/ocdi/pilvora/pull/83) ·
  [Empty Personal folders](https://github.com/ocdi/pilvora/pull/89)
- [x] Document the [upgrade for unnamed profiles](docs/release-notes.md#migrate-an-unnamed-profile)
  and publish a reproducible [local benchmark baseline](benchmarks/README.md)
  in the repository.

## Everyday Linux desktop use

- [x] Select a SharePoint Online document library by site URL or drive ID.
  Reuse the selected ID across logins and isolate cached data by user.
- [x] Connect to OneDrive for Business and a SharePoint Online document
  library in a manual live check. [Tenant verification](https://github.com/ocdi/pilvora/issues/10)
- [x] [Reconnect without remounting](docs/cache.md#work-offline-and-reconnect).
  Keep cached reads and queued edits available for supported operations.
  [Simulated suspend tests](docs/development.md#interrupted-editor-saves)
  cover version checks and revoked access.
- [ ] Repeat reconnect and queued-save checks through a real desktop suspend
  and network change. Verify final bytes and recovery of competing edits on a
  live test drive. [Recovery verification](https://github.com/ocdi/pilvora/issues/8)
- [x] Record a [reproducible local baseline](benchmarks/README.md) for cold and
  warm listings, previews, reads, saves and renames, including short idle runs
  and simulated latency.
- [ ] Measure live Graph requests, network bytes, latency and time to confirm
  remote saves. Compare clients on equivalent workloads and include extended
  idle traffic with multiple libraries mounted.
  [Benchmark tracker](https://github.com/ocdi/pilvora/issues/32)
- [ ] Complete [application compatibility checks](https://github.com/ocdi/pilvora/issues/36),
  including live ONLYOFFICE XLSX and PPTX saves, independent remount checks and
  offline recovery. The [compatibility guide](docs/compatibility.md) records
  the workflows tested so far.

## Sharing and shared folders

- [x] Follow **Add shortcut to My files** folders in OneDrive. Track the
  owning drive and item ID separately from the shortcut. Protect shortcuts
  from deletion through the mount.
- [x] [Mount a shared folder with optional immediate uploads](docs/sharing.md#mount-a-folder-from-a-link) from a Microsoft sharing link and save it as a desktop profile.
- [x] [Inspect permissions, invite people and create or copy links](docs/sharing.md#inspect-and-add-access)
  through **Share…** in Nautilus and `share` in the CLI. Confirm the
  audience and view or edit access before granting access.
- [x] Disable sharing links and remove individual recipients from supported
  work or school links.
- [x] Change or remove identifiable individual direct permissions in Files
  and the CLI.
- [ ] Verify sharing with disposable Personal and work items, including
  named permissions with link data ([#4](https://github.com/ocdi/pilvora/issues/4)).
- [ ] Verify transfers, delta changes, view-only shares, concurrent edits,
  revoked access and recycling with two Microsoft accounts and a disposable
  shared folder. Check that failed saves remain available for
  [recovery](docs/sharing.md#recover-a-failed-save).

## 1. Persistent metadata and remote changes

- [x] Store drive-relative paths and reuse cached files, ranges, pins and
  listings when [changing the mounted folder](docs/cache.md#changing-the-mounted-folder).
- [x] Store complete directory listings in the profile's SQLite database.
  Reuse them after remounting, including empty directories. Keep a time-based
  refresh path when change tracking is unavailable.
- [x] Poll [Graph delta](https://learn.microsoft.com/graph/api/driveitem-delta)
  in the background. Handle paging, moves, deletes, expired cursors and
  interrupted polls. Refresh affected listings and invalidate kernel caches.
- [x] Verify the Graph delta baseline and next poll on a personal folder
  binding with the [live test](docs/development.md#live-graph-delta-test).
- [ ] Verify the same round trip on a work drive and SharePoint. Check changes
  from a second device, including a conflicting pending edit.
  [Tenant verification](https://github.com/ocdi/pilvora/issues/10)

## 2. Visibility and recovery

- [x] Add `status --watch`: connectivity, last successful poll, active
  transfers, progress, queue depth, conflicts, retries and cache hit rates.
- [x] Add `cache stats` and `cache clear`. Show full files and byte ranges
  separately. Only remove clean, unpinned data.
- [x] Retry transient network errors and throttling with bounded backoff
  and `Retry-After`. Reconcile uncertain writes before replaying them;
  keep version conflicts available for manual recovery.
- [x] Resume interrupted large uploads with protected upload session state.

## 3. Offline access

- [x] Add `cache pin` and `cache unpin` for files and folders, including
  capacity checks, progress and an indication of incomplete downloads.
- [x] Browse cached folders and read available bytes without connectivity.
  Clearly distinguish missing data from empty files or directories.
- [x] Allow offline edits with durable journaling, version checks on
  reconnect and recovery when both copies changed.

## 4. Filesystem and developer workflows

- [x] Journal new folders in write-back mode. Allow local tree copies while
  Graph is busy, reconcile parents before children and sync up to three
  independent items in parallel.
- [x] Journal file moves between folders, reuse directory listings and
  prioritize pending destination folders. Protect files revealed by a merge.
- [x] Notify about conflicts and [review them in the tray or terminal](docs/recovery.md#review-file-conflicts),
  including numbered copies and version-checked overwrites.
- [x] Support safe removal of empty folders. Check remote contents and
  outstanding local changes before recycling anything.
- [x] Report OneDrive quota and available space in Nautilus and `df`;
  distinguish local space needed for staging writes.
- [x] Offer opt-in local-only directories such as `node_modules`, `.venv`,
  `__pycache__` and `target`. Keep their contents outside the evictable cache.
- [x] Explore opt-in `.gitignore` rules with a preview of excluded files.
  `preview` evaluates new paths using explicit, directory-only rules.
- [x] Evaluate symlinks, timestamp preservation and Linux permissions,
  including interoperability and safe handling of links from remote devices.
  See [Linux metadata and interoperability](docs/filesystem.md#linux-metadata-and-interoperability)
  for the supported subset and rationale.

## Other follow-ups

- [ ] Review the signed APT prototype and agree on package hosting and signing
  ownership before publication. [Linux package repositories](https://github.com/ocdi/pilvora/issues/34)
- [ ] Use desktop and live transfer measurements to prioritize configurable
  [bandwidth limits](https://github.com/ocdi/pilvora/issues/6).
- [ ] After live Office lock and recovery checks, evaluate optional
  [Graph beta lock details](https://github.com/ocdi/pilvora/issues/74) for
  explaining why an upload is waiting.
- [ ] Revisit **Shared with me** discovery when a supported Graph path is
  available. Check for duplicate shortcuts, loops and account isolation.
- [Personal Vault](https://github.com/ocdi/pilvora/issues/2) remains a known
  limitation. Use OneDrive on the web for access.
