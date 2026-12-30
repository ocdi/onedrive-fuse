# 0011. Keep shared file downloads off the FUSE dispatch threads

**Accepted · 2026-12-24**

**Superseded by** [0014](0014-preview-navigation.md) for ordinary read scheduling.

**Updated 2026-12-30:** The original per-handle limits and seek, expiry
and close rules below are superseded by the [mount session cache](../sharing.md).
VLC opens the same file several times and jumps between index entries.
Keep verified ranges in a 64 MiB, 256-entry RAM cache across those opens
and in the disposable disk cache under a separate key containing the
destination, relative path, file ID, version and size. Verify access and
version on first use after remount or invalidation. Disk hits cannot
be used through the ordinary drive namespace or an offline mount.
Sequential misses can grow to 4 MiB. A zero TTL still disables buffering.
Remote changes may remain undetected for the lifetime of the mount.

## Context

On a [read-only shared mount](0002-shared-shortcuts.md), 15 video
thumbnailers repeatedly requested small ranges. We observed 16–17
outstanding FUSE requests. Verifying the shortcut, getting the owner's
metadata, transferring bytes and checking the file at its path took about
three seconds per range in total. Eight dispatch threads could all be
busy serving previews when Files asked for a directory.

## Decision

- Hand shared file reads to six workers. Keep lookups, directory listings,
  interrupts and releases on the FUSE dispatch threads. Ordinary drive
  reads keep their [existing cache](0005-adaptive-reads.md).
- Queue up to 128 requests without allocating download buffers. Return
  `EAGAIN` on overflow. Take the oldest request whose handle is free.
  Recheck for buffered bytes when it starts.
- Verify each transfer as before. Start at the requested offset with
  64 KiB or the requested length if larger. Grow by a factor of four
  for sequential reads up to 1 MiB of read-ahead, clipped at EOF.
  Keep at most 32 windows in RAM, one per open handle. Serve only the
  next unread bytes for up to five seconds or the configured TTL,
  whichever is shorter. A zero TTL fetches exactly the requested bytes.
  A failed access check invalidates buffered reads across handles.
- On `FUSE_INTERRUPT`, remove the matching request and reply `EINTR`.
  On final release, discard the handle's buffer and cancel remaining work.
  Check for cancellation between network operations. Only one party can
  take the reply, even when a transfer finishes during cancellation.

## Alternatives and consequences

Adding dispatch threads alone lets more previews compete for them. A
separate queue uses the operation type that FUSE supplies; guessing user
intent from a process name is unreliable with sandboxed thumbnailers.
Other slow operations can still occupy dispatch threads, and a cold
listing still needs Graph. Closing a tab might leave helpers running.
Linux can delay release or omit an interrupt. An HTTP request in progress
can finish before a worker notices cancellation.

Read-ahead trades extra bytes on short probes for fewer requests. An
already verified range can supply sequential bytes briefly after a remote
change. Seeking or reopening requires a fresh transfer. No shared bytes
are saved to the drive cache.

## Checks

The disposable FUSE tests in `tests/shared.rs` hold all six workers busy
while listing shared and ordinary folders, interrupt a queued reader and
an active reader, and check the bytes transferred. Sixteen consecutive
4 KiB reads use one transfer. Revisit the limits if previews still delay
navigation, queue saturation becomes common or short probes waste
bandwidth on real mounts.
