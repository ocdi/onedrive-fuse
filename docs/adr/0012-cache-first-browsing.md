# 0012. Serve cached directory listings while checking for changes

**Accepted · 2026-12-25**

**Superseded by** [0014](0014-preview-navigation.md) for repeat visits to shortcut roots.
See [0015](0015-shared-delta.md) for persistence inside incoming shares.

## Context

A 2,860-entry folder took nine seconds to list even with larger Graph pages.
Files can also enumerate many sibling folders to show item counts. Waiting
for each expired listing makes navigation depend on network latency.

## Decision

- With delta tracking enabled, use the last complete directory snapshot for
  lookup, attributes and enumeration. Overlay local directories and journals.
  Keep one ordered set of names and inode numbers per directory stream.
- Commit unambiguous file changes, the member index and the delta cursor
  together. Preserve the original full listing timestamp. On an incomplete
  change, mark the snapshot stale and schedule a refresh for browsed folders.
  Discard snapshots of detached subtrees and those invalidated for mutations.
- Use one bounded, deduplicating refresh queue. Fetch outside filesystem and
  database locks. Compare inode, invalidation generation, timestamp and disk
  contents before publishing. Notify the kernel after releasing locks.
- Store [shortcut](0002-shared-shortcuts.md) names and alias, drive and folder
  IDs alongside the listing in the private database. Recheck collisions on
  restoration. Owner labels, destination labels and shared target listings
  stay in memory. Verify access online before listing the target or fetching
  bytes. Never infer access from a saved link.

## Alternatives and consequences

Longer expiry alone still blocks on the first access after expiry. Recursively
prefetching a drive would consume requests for folders the user never visits.
Here, previously visited folders can briefly show obsolete names or counts.
The last usable listing can remain visible through an outage. Opening or
changing a file still uses the normal freshness and version checks. FUSE
invalidation cannot force every file manager to rescan an open window.

## Checks

Exercise remounts with blocked requests, partial and complete changes,
shortcut revocation, queued edits, replaced folders and multi-page scans.
Revisit concurrency if unrelated checks accumulate behind a large refresh.
