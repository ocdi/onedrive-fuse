# 0009. Let writable mounts opt out of GNOME Trash

**Accepted · 2026-12-24**

## Context

GNOME Files can move deleted items into a hidden folder on the volume.
OneDrive syncs that folder, so the files still consume space. A normal
unlink of a synced file already uses the Microsoft Graph recycle operation.
Local-only files and new files awaiting upload have no such recovery.

## Decision

Keep desktop Trash enabled by default. On writable mounts with
[`no_trash`](../filesystem.md#skip-gnome-trash), answer GIO's lookup of
`.Trash-<uid>` at the selected mount root with a mode `000` regular file
only when the ordinary lookup finds no entry. Propagate lookup errors.
GIO sees a non-directory and reports `access::can-trash` as false without
changing `access::can-delete`. Nautilus supplies the confirmation.

Use a separate inode with zero lookup lifetime. Exclude it from directory
listings, snapshots, journals and uploads. Block creation and name changes
at the virtual file. Real entries take priority, including existing Trash
folders and entries discovered on refresh. Never convert a failed Trash
request to an unlink. Preserve the existing file and folder deletion checks.

## Alternatives and consequences

The Nautilus extension can add string attributes but cannot set the
boolean GIO uses. Rejecting `mkdir` alone still advertises Trash on a
writable root. GIO supports `x-gvfs-notrash`, but recording that userspace
option failed after mounting with the unprivileged helper on the test host.

The exact name is reserved while absent. This is a hint for GIO clients,
not a guarantee for every desktop. Revisit it if GIO changes its probe or
a reliable unprivileged mount option becomes available. Test root and
nested files, actual Trash requests, existing data, scoped mounts and
offline remounts. Check the Nautilus menu and confirmation on a disposable
writable mount when upgrading GNOME.
