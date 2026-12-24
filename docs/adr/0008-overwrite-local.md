# 0008. Replace a conflicted local edit with the verified OneDrive version

**Accepted · 2026-12-24**

## Context

Both original conflict choices send local data to OneDrive. A user may
instead want to discard an unsynced edit and use the online file. Clearing
the journal first would lose the edit if the online copy became unavailable.

## Decision

Extend [selection review](0006-nautilus-actions.md) with **Overwrite local**
for file edits with an existing online file. The original overwrite is
labelled **Overwrite online**. The GTK confirmation names the affected
paths, states which edits will be lost and defaults to Cancel. Older mounts
do not advertise the new action. Move conflicts require a separate choice
about the original source, so local replacement is unavailable for them.

The mount consumes a one-use ticket and stages the full reviewed version
outside filesystem locks. Verify the online identity, eTag and download
length. Recheck the inode, open handles, local blob and directory snapshot
before publication. Switch the cache record, remove obsolete ranges and
update the saved listing in one SQLite transaction. Unlink the old bytes
only after commit. Refresh the mounted file and report completed replacements
separately from queued uploads. Never upload, recycle or rename online.

## Alternatives and consequences

Leaving a backup in OneDrive would duplicate **Keep both**. Users who want
an independent local copy can use [rescue](../recovery.md#rescue-a-file).
The download temporarily requires space for both copies. Normal pin and
cache eviction rules apply to the clean result. A batch can partially
succeed; skipped conflicts require another review.

Retest open files, changed versions, missing targets, interrupted downloads,
transaction rollback, repeated tickets and pinned offline reads when the
cache or conflict protocol changes.
