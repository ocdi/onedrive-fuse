# 0003. Summarize folder availability from bounded local snapshots

**Accepted · 2026-12-24**

**Supersedes** the unknown-folder display rule in
[0001](0001-nautilus-status.md). The read-only socket and mount ownership
of status remain unchanged.

## Context

An unmarked folder gives no indication of what will be available offline.
Checking just its immediate children can hide missing files several levels
down. A pinned snapshot can also predate changes to the folder.

## Decision

Use the same SQLite read transaction for the visible directory, its
descendants, matching file versions, cached ranges and pending changes.
Walk only the listings that the mount already has. Invalidate old subtrees
when a parent listing shows a missing or replaced folder identity.

- A green check requires complete coverage of the mounted contents. A
  solid green check additionally requires a completed pin covering the
  folder and protected file copies. Empty files need no cached bytes.
- A partial range, or both missing and downloaded files, establishes
  partial availability. Stop exploring that subtree once this is known.
- Use a question mark when the folder is known but its contents cannot be
  verified. If some data is present, use the partial emblem and explain
  the uncertainty in the text column. Leave entries blank if the mount
  cannot supply status at all.
- Check the journal first so early exits cannot hide pending work or
  conflicts. A move affects both ancestor chains.

Limit the extra work per directory request to 50,000 entries and 8 MiB of
serialized descendant listings. Treat skipped contents as unknown. Return
each directory to Nautilus independently; a new tab can request status
while older tabs are refreshing.

## Alternatives and consequences

Recursively listing the mount would trigger Graph requests. Persisting
totals would require updating ancestors on downloads, eviction, moves,
remote changes and recovery. The bounded walk avoids that bookkeeping
but may give incomplete answers for large trees. A badge describes the
last usable local view; unpinned data can still be evicted.

Revisit incremental totals if profiling shows repeated walks delaying
visible entries or too many incomplete answers. Test nested partial reads,
replaced folders, pending moves, limits, and arrivals during a refresh.
Measure the time Nautilus spends before requesting status separately from
the time to supply an emblem.
