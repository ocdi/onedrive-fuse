# 0014. Keep preview downloads and repeated shortcut counts off the navigation path

**Accepted · 2026-12-25**

**Superseded by** [0015](0015-shared-delta.md) for shared directory checks and persistence.

**Supersedes** [0011](0011-shared-reads.md) for ordinary read scheduling
and [0012](0012-cache-first-browsing.md) for shortcut root listing reuse.

## Context

During a preview burst, a cached 2,860-entry directory took over half a
second to enumerate. GNOME Files 51 also counts sibling folders serially
before asking extensions for emblems. Six slow shortcut counts delayed
emblems by several seconds in a disposable mount.

## Decision

- Serve complete files and open-window hits directly. Dispatch other ordinary
  reads to six workers, queue up to 128 requests and serialize misses per
  inode. Recheck the inode after moves. Use distinct reader handles so a
  release cancels only that reader. Skip reader flushes on inherited closes.
  Check for interrupts between Graph operations and before caching bytes.
- Give virtual inodes a separate low-bit range. GIO compares inode numbers
  using a signed 32-bit difference and Files processes the batch in reverse.
  This can put ordinary counts ahead of cold shortcuts. Correctness does
  not depend on the order.
- With background refresh enabled, allow browsing a previously verified
  shortcut root from memory for up to five minutes after verification.
  On expiry of the usual TTL, queue a single recheck for that destination.
  One worker handles up to 128 waiting destinations. Skip late results if
  edits, a foreground check, alias removal or an access failure intervened.
  Preserve enumeration offsets across successful refreshes.
- Keep the first visit, nested expired listings and mutation checks on the
  existing synchronous path. Preserve file verification and [owner-specific
  save checks](0013-shared-writes.md). Never restore owner listings from disk.

## Alternatives and consequences

More dispatch threads alone cannot speed up serial counts. Prefetching
every destination would contact owners even when no one requests a count.
The chosen approach can briefly display obsolete metadata, including names
after revocation. A failed recheck invalidates that destination. Other
destinations keep their own snapshots. A cold or very old listing may still
delay emblems. A running HTTP request can finish after cancellation.

## Checks

`tests/shared.rs` exercises blocked reads, cancellation, duplicate aliases,
multi-page listings and revocation during refresh. Revisit the age limit
and queue sizes if stale counts or saturation become common. Check ordering
again when Files or GIO changes how it enumerates directories.
