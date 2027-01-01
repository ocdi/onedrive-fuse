# 0017. Queue child-first deletes and require confirmation for whole trees

**Accepted · 2026-12-26**

## Context

[Issue #1](https://github.com/ocdi/pilvora/issues/1) exposed a gap
between Linux `rmdir` and [Graph DELETE](https://learn.microsoft.com/graph/api/driveitem-delete).
Graph can move an entire directory to the Recycle Bin. A file may arrive
after an empty listing without changing the folder eTag. A folder content
tag can guard that race, but the service sometimes omits it. Synchronous
checks also kept unrelated operations waiting for the network.

## Decision

Ordinary write-back deletes reserve a drive-relative name in SQLite with
the observed remote ID and version. Lookups and listings hide reserved
names. Workers claim leaves, do network I/O outside the namespace lock
and publish completion before scheduling a parent. An unvisited folder
may need a listing to tell a recursive caller to descend.

For an ordinary folder, request the cTag explicitly, confirm identity,
child count and raw children, then prefer to condition the recycle on that cTag.
Missing validators, conflicts and uncertain results cancel the request
and its queued ancestors. Refresh affected listings and show recovery
advice separately from pending work. Replay unstarted requests on sync
or online write-back remount. Cancel interrupted requests on recovery:
a lost response may precede a manual restore.

Personal profiles default to using the folder eTag when the content tag
is unavailable or unusable. The child count and raw listing must still show
an empty folder. The eTag cannot guard against all new arrivals, so a child
added after the final check can be recycled with its folder. A profile can
disable this fallback to require a usable content tag.

The separate **OneDrive → Recycle folder…** command in Nautilus explicitly
includes unseen and newly arriving children. Bind a short-lived single-use
confirmation to the path, folder ID and eTag. Recheck the selection,
protected paths, open handles and journals after confirmation. Verify
the remote folder and recycle by ID with `If-Match` on its eTag. Keep
the in-flight operation visible in the queue and never replay it.

## Alternatives and consequences

A caller's PID and an initial `rmdir` cannot establish recursive intent.
Repeated empty listings cannot close the last race. Moving a folder to
a staging directory could change inherited permissions. The explicit
command keeps that choice in the UI. GNOME Trash behavior remains
controlled by [the existing profile option](0009-gnome-trash.md).

Individual deletes incur a durable SQLite commit each. On slow storage,
the whole-folder command saves local commits as well as network requests.
Cancelled parent removal cannot undo successful child deletes.

## Verification

Exercise recursive deletion, concurrent additions, file replacement,
shutdown, offline resume and interrupted requests on disposable storage.
Check `If-Match` and HTTP 412 with loopback HTTP. Test expired, reused
and stale confirmations and rejection of protected trees. Revisit the
ordinary guard if Microsoft provides an atomic empty-only recycle operation.
