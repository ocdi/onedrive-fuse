# 0007. Retry uploads explicitly refused by an online lock

**Accepted · 2026-12-24**

## Context

With a workbook open in Excel Online, Graph accepted the version check
and upload session, then returned HTTP 423 on the data transfer. The
client kept the edit as `pending` even after the lock could have expired.

## Decision

Record `locked` in the file journal when a version check, session creation
or data upload returns 423. Keep the local save, original ID and eTag.
Further saves can replace the local bytes. The [desktop status](0001-nautilus-status.md)
shows an online lock on the file and its ancestors.

Use the existing write-back queue to retry after 10 seconds, doubling
the wait up to two minutes. Honor longer `Retry-After` delays during the
mount. Release the worker and inode between attempts. Start each attempt
with a version check. After a verified replacement is refused at session
creation or chunk upload, retain the remote cTag and size alongside the
original path, ID and eTag. A metadata-only change can advance `If-Match`
when the same item and exact name still have that content and size.
Keep the strict eTag check when no verified content was recorded. A changed
target requires conflict review. Cancel a session after an explicit chunk
lock refusal, keeping the local save and retry deadline even if cancellation fails.
Leave waiting files in the journal at shutdown. A new online write-back
mount starts with fresh timers.

## Alternatives and consequences

Sleeping in the upload request would hold the inode and occupy a worker.
Retrying every `pending` file could repeat an operation with an unknown
outcome. A failed upload-status probe, generic busy error or lost response
does not establish that the server rejected a write. Those cases retain
the existing recovery rules, including manual `sync` for old pending files.

Retest repeated saves, editor renames, independent uploads, shutdown,
remount and simultaneous online edits if the queue or Graph semantics
change. Revisit the intervals if long-lived locks cause throttling.
