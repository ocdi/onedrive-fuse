# 0006. Verify live cache actions and limit conflict review to the selection

**Accepted · 2026-12-24**

## Context

The mount owns open handles, the journal and credentials. A menu may stay
open while an editor saves, a move completes or a profile remounts. A
green check describes local availability and cannot confirm that the same
version still exists online.

## Decision

- Build the menu from [local status](0001-nautilus-status.md), including
  explicit and inherited pins. Recheck mount ID, device and relative names
  on activation. Both peers check UID. Use separate sockets for status,
  cache actions and conflict review. Keep Graph requests out of Files and
  network waits outside filesystem locks taken by the action worker.
- **Free up space** gets a fresh backend listing per affected parent.
  Match the file's name, ID, eTag and size. New ranges record total file
  length. Older ones require a matching saved listing to establish length.
  Recheck the inode, journal, local-only roots, pins, version and blob
  lengths before removing any data for that file. Skip failures and
  continue with eligible siblings. Never initiate an upload or a remote
  delete. [Preserve desktop previews](0004-free-space-previews.md).
- Pin a snapshot using the existing CLI pin records. Stage downloads
  privately and recheck the inode and parent listing before publication.
  A failed pin can leave protected incomplete data for a retry. Removing
  an explicit pin is a separate operation.
- **View online** resolves the selected path to Graph's `webUrl` and
  validates the Microsoft browser address. Never use a transfer URL.
- Pass the conflict selection to the GTK helper via stdin. The mount
  filters paths by component before requesting remote details. The same
  worker issues and consumes one-use tickets for all review interfaces.
  Only reviewed tickets can be applied. Overwrite requires confirmation.

## Alternatives and consequences

Running unmounted CLI commands against a live cache would bypass inode
coordination. Relying only on the journal would miss a remote replacement
or deletion. A fresh listing costs network time and still cannot prevent
someone changing OneDrive after the check. Normal LRU eviction and the
unmounted `cache clear` retain their existing local policies.

Revisit batching if large listings delay actions. Test missing, changed
and unreachable files, queued edits, stale reviews, remounts, manual
recovery and mixed selections. Verify that desktop actions never block
status updates and that **Keep both** refreshes the original folder.
