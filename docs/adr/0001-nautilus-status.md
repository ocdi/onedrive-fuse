# 0001. Serve local status to an optional Nautilus extension

**Accepted · 2026-12-24**

**Superseded in part by [0003](0003-folder-availability.md):** display a
question mark for a known folder whose contents cannot be verified.

## Context

A locally successful save or move can still be waiting for OneDrive.
Opening a large directory must stay responsive even when Graph is slow
or unreachable. Multiple profiles can mount different subfolders and use
custom state directories.

## Decision

The Rust mount owns status. A thin `nautilus-python` extension supplies
emblems in grid and list views and a text column for accessibility. Keep
the tray, Nautilus and the mount independently usable.

- Discover live mounts by Linux mount ID and owner. Address the versioned
  Unix socket by FUSE device number so it also works in a different mount
  namespace. Check the peer UID at both ends before sending
  names or status. Keep the protocol read-only.
- Group lookups by directory using GLib asynchronous I/O. A Python worker
  stalled in Nautilus 51 between extension callbacks. Consult a read-only
  SQLite snapshot scoped to the selected folder. Never fetch Graph data,
  read file content or change cache recency for a badge.
- Prioritize conflicts and interrupted changes over pending work, then
  pin and cache state. A preview range alone cannot establish availability.
  A pin describes a snapshot. Never infer a complete subtree from a folder
  listing. Omit the emblem when status is unknown.
- Refresh tracked entries, invalidating only changed results. A missing
  mount, older binary or unavailable extension must leave ordinary browsing
  functional. A future action such as freeing space must recheck the live
  mount and journal independently of displayed state.

## Alternatives and consequences

Reading profile databases directly couples Nautilus to migrations and
risks displaying another folder's state. Per-file CLI invocations or
network lookups amplify the cost of thumbnails and large listings. A
native extension would avoid the Python loader dependency but adds a
compiled module inside the file manager.

Local results can lag changes by a refresh interval. Test cold and warm
listings, offline edits, stale versions, partial reads, pin inheritance,
mount changes and socket failures. Check that closing a tab releases its
file references and that a refresh never triggers a download.
