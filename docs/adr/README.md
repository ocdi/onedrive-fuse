# Architecture decision records

An ADR explains a choice that affects several parts of the client, user
data, or a public interface. The [roadmap](../../ROADMAP.md) tracks delivery.
An accepted design can still have unfinished work.

| ADR | Decision | Status |
| --- | --- | --- |
| [0001](0001-nautilus-status.md) | Serve local status to an optional Nautilus extension | Accepted |
| [0002](0002-shared-shortcuts.md) | Represent OneDrive shortcuts as generated links into `.shared-dest` | Proposed |
| [0003](0003-folder-availability.md) | Summarize folder availability from bounded local snapshots | Accepted |
| [0004](0004-free-space-previews.md) | Keep desktop thumbnails separate when freeing OneDrive space | Accepted |
| [0005](0005-adaptive-reads.md) | Size range requests for previews and sequential reads | Accepted |
| [0006](0006-nautilus-actions.md) | Verify live cache actions and limit conflict review to the selection | Accepted |
| [0007](0007-locked-uploads.md) | Retry uploads explicitly refused by an online lock | Accepted |
| [0008](0008-overwrite-local.md) | Replace a conflicted local edit with the verified OneDrive version | Accepted |
| [0009](0009-gnome-trash.md) | Let writable mounts opt out of GNOME Trash | Accepted |
| [0010](0010-browser-sign-in.md) | Offer desktop browser sign-in with PKCE and a temporary loopback callback | Accepted |
| [0011](0011-shared-reads.md) | Keep shared file downloads off the FUSE dispatch threads | Accepted |
| [0012](0012-cache-first-browsing.md) | Serve cached directory listings while checking for changes | Accepted |
| [0013](0013-shared-writes.md) | Save shared edits synchronously against the verified owner | Accepted |
| [0014](0014-preview-navigation.md) | Keep preview downloads and repeated shortcut counts off the navigation path | Accepted |
| [0015](0015-shared-delta.md) | Check incoming folders with separate delta cursors and cache visited listings | Accepted |
| [0016](0016-auth-recovery.md) | Renew access tokens after suspend and report authentication failures | Accepted |
| [0017](0017-queued-deletes.md) | Queue child-first deletes and require confirmation for whole trees | Accepted |

## Adding a decision

Use the next four-digit number and a short descriptive filename. Include
the date, status, context, decision, alternatives, consequences and checks
that would change the decision. Link the record here and from related work.

Start with **Proposed** when a safety or feasibility question remains.
Mark it **Accepted** when the design is agreed, or **Rejected** with a
reason. If an accepted decision changes, add another record and link both
ways using **Superseded by** and **Supersedes**. Preserve the original
rationale.
