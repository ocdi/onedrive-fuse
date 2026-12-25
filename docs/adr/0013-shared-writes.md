# 0013. Save shared edits synchronously against the verified owner

**Accepted · 2026-12-25 · Experimental implementation**

## Context

Users want to move files into a shared folder and edit them from Linux.
[Shared shortcuts](0002-shared-shortcuts.md) can be moved, replaced or
revoked independently of an open editor. The primary drive journal and
delta cursor cannot establish the state of files in another drive.

## Decision

- Keep generated relative symlinks. Protect the alias, the `.shared-dest`
  directory and each target root against namespace changes. Suppress key
  enumeration on writable mounts so ordinary recursive scans skip the
  destinations. Linux follows links before issuing child requests. An
  explicit key path has the same access as the visible shortcut.
- Opt in with the shared-folder setting and writable access. Request
  delegated `Files.ReadWrite.All`. Actual edit permission may vary per item;
  Microsoft can refuse a write even after a successful read.
- Choose a verified alias for the target when opening a writer. Keep its
  identity for subsequent saves, even when several aliases share a key.
  Verify the parent relative to the original target, then address it by
  owner drive and folder ID. Use exclusive creation or a conditional update
  by item ID and eTag. Recheck before the last chunk of a multipart upload.
  Confirm the uploaded version and size. These checks span multiple Graph
  requests; an in-flight operation may still finish after a permission change.
- Use one writer per shared path. Stage its contents in the private profile
  and save on `fsync` and close. Same-folder editor replacement supports
  renaming an open temporary file. Graph can condition only one operation
  at a time, so verify the updated destination before recycling the source.
  A partial failure can leave both files. Empty-folder deletion retains
  the ordinary child-count, raw listing and cTag checks.
- Return `EXDEV` across destinations. Applications such as GNOME Files
  can copy and then delete. Never implement a cross-drive move by passing
  an owner ID to the primary drive.
- Keep failed or interrupted working copies outside the ordinary journal.
  An advisory file lock distinguishes a live edit from a recovery copy.
  [Manual recovery](../sharing.md#recover-a-failed-save) prevents retries
  against a newly shared folder at the same path.

## Alternatives and consequences

Projecting writable directories in place of symlinks would expose shared
contents to recursive deletion of an ancestor. Background saves would
require a durable owner-specific journal, conflict review and revocation
rules. Synchronous saves cost additional network round trips and temporary
disk space. Ordinary files keep the profile's chosen write policy.

## Checks

Disposable two-drive FUSE tests cover GIO saves and transfers, duplicate
aliases, direct access, denied operations, changed versions, lost access,
retargeting and recovery. Before treating this as stable, verify the same
flows with two Microsoft accounts, including locked files, large uploads
and owner-side recycling. Revisit the design if Graph cannot enforce
conditional changes or desktop tools traverse hidden roots unexpectedly.
