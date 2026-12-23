# OneDrive FUSE roadmap

Work in priority order. Keep personal and work state separate, fetch file
contents on demand and preserve unsynced changes through crashes, conflicts
and cache maintenance.

## 1. Persistent metadata and remote changes

- [x] Store complete directory listings in the profile's SQLite database.
  Reuse them after remounting, including empty directories. Keep a time-based
  refresh path when change tracking is unavailable.
- [x] Poll [Graph delta](https://learn.microsoft.com/graph/api/driveitem-delta)
  in the background. Handle paging, moves, deletes, expired cursors and
  interrupted polls. Refresh affected listings and invalidate kernel caches.
- [x] Verify the Graph delta baseline and next poll on a personal folder
  binding with the [live test](README.md#development).
- [ ] Verify the same round trip on a work drive. Check changes from a
  second device on both account types, including a conflicting pending edit.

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
  See [Linux metadata and interoperability](README.md#linux-metadata-and-interoperability)
  for the supported subset and rationale.
