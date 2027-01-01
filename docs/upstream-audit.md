# Linux OneDrive client regression audit

Initial search: 2026-12-28 at `4bfe92f`. Rename follow-up: 2026-12-30 UTC
at `9d8779b` plus the tests below. Scope: [#33](https://github.com/ocdi/onedrive-fuse/issues/33).

Local tests cover writing through a rename, [rename and unlink during a first
upload](#upload-races), rejected moves, lost replies, queued children and
[remote deletion](#remote-deletion). See also the [folder rename and listing expiry tests](#folder-renames-and-listing-expiry).

## Coverage

GitHub Issues search: `repo:OWNER/REPO is:issue in:title TERM`, both states,
no date cutoff, default ranking. Counts are hits before triage. Screened the
first eight titles per query (all when fewer), then selected reports for
impact, reproduction detail and relevance. This is a sample. The tables
record the scenarios investigated, including the five onedriver seeds.

| Repository | `deleted` | `hang` | `memory` | `auth` | Additional searches |
| --- | ---: | ---: | ---: | ---: | --- |
| jstaf/onedriver | 3 | 0 | 3 | 4 | Direct lookup: 435, 414, 350, 348, 332 |
| abraunegg/onedrive | 32 | 1 | 11 | 11 | `is:open` without title filter: 8 |
| rclone/rclone | 1 | 1 | 0 | 1 | Prefix each column term with `onedrive`; `vfs rename`: 10 |

Also screened the first five results of each supplemental state search:
abraunegg open issues above, rclone `is:open in:title onedrive` (34) and
`is:closed in:title vfs rename` (2). Title terms miss synonyms and reports
where only the body identifies the backend. Versions below are reported
builds, not affected ranges; `?` means unknown. Open/closed refers to upstream.

The follow-up used the same search with separate `is:open` and `is:closed`
filters. Screened up to five titles per state, then checked the discussions
and linked fixes for the rows added or reassessed below. Counts overlap the
initial sample.

| Repository | Title terms | Open hits | Closed hits |
| --- | --- | ---: | ---: |
| jstaf/onedriver | `rename` | 1 | 3 |
| abraunegg/onedrive | `rename` | 0 | 20 |
| rclone/rclone | `vfs rename` | 8 | 2 |
| rclone/rclone | `onedrive rename` | 1 | 0 |

**Tested** names a regression for the indicated behavior. **Handled by design
but unverified** identifies a guard without an exact reproduction.
**Potential gap** needs a focused check. **Inapplicable** identifies a
different mechanism. A **confirmed defect** requires a local reproduction;
none was established in this sample.

## File contents and unexpected cloud changes

| Report / version | Trigger and impact | Upstream outcome | Local assessment and evidence |
| --- | --- | --- | --- |
| [onedriver 435](https://github.com/jstaf/onedriver/issues/435) · ? | Editor saves on focus loss while renaming an open note; I/O error and empty file reported. | Closed when reporter stopped using the client; sequence uncertain. | **Tested** for writes spanning rename. [Mount test](../tests/mount.rs) `rename_and_move_preserve_open_handles_and_inodes` checks both writes at the new name and absence of the old name. See [upload races](#upload-races) for different timing. |
| [onedriver 350](https://github.com/jstaf/onedriver/issues/350) · ? | Reopen after remote change; stale or appended bytes despite current metadata can lead to overwriting newer data. | [351](https://github.com/jstaf/onedriver/pull/351) identified append behavior; alternate [359](https://github.com/jstaf/onedriver/pull/359) merged. Maintainer expected 0.14.1 to address it, including stream hashing. | **Tested** with a fresh listing: [Cache::acquire](../src/cache.rs), [reopening_a_changed_file_replaces_all_cached_bytes](../tests/cache.rs) checks shorter replacement, length and bytes. |
| [onedriver 332](https://github.com/jstaf/onedriver/issues/332) · Personal API change | Missing SHA-1 removes a previously available integrity check. | [333](https://github.com/jstaf/onedriver/pull/333) switched to QuickXorHash. | **Tested** in [integrity.rs](../src/graph/integrity.rs): `checks_each_available_hash_even_for_same_size_corruption` and `checks_length_without_hashes_and_propagates_write_errors`. QuickXorHash is enabled on 64-bit targets only; length alone cannot detect same-size changes. |
| [onedriver 473](https://github.com/jstaf/onedriver/issues/473) · 0.15.0 | Remote delete leaves a visible entry that fails on open with 404. | Open. | **Tested** locally: [with_listing](../src/fs.rs) drops the entry on refresh after a missing-file error. [Deletion tests](#remote-deletion) also check recovery of queued edits. |
| [rclone 10251](https://github.com/rclone/rclone/issues/10251) · 1.75.1 and [10256](https://github.com/rclone/rclone/issues/10256) · 1.75.2 | VFS first upload races unlink or rename; old object survives. The second report uses zero write-back delay. | Open; [10738](https://github.com/rclone/rclone/pull/10738) proposes a close-time rename fix. | **Tested**: [change_name and unlink_file](../src/fs.rs) during [write-back](../src/writeback.rs), [before and after backend commit](#upload-races). |
| [onedriver 158](https://github.com/jstaf/onedriver/issues/158) · 0.11.1 | Rename an empty file before its first upload; bad descriptor. | Open; maintainer suspected a race obtaining the remote ID. | **Tested** before dispatch: [move_new_save](../src/fs.rs) retargets the queued creation. [Only the new name is uploaded](#upload-races). |
| [rclone 6809](https://github.com/rclone/rclone/issues/6809) · 1.61.1 | Rename then remove a directory before delayed uploads start; children still appear online. | Reporter verified the [queued path fix](https://github.com/rclone/rclone/commit/fdfecb9eb8dff71cb7cda457b1f7f389953524aa), announced for 1.62. | **Tested**: [require_no_edits](../src/cache.rs) blocks the initial rename with `EBUSY`. [Queued child test](#upload-races) checks cancellation and restart. |
| [rclone 10059](https://github.com/rclone/rclone/issues/10059) · 1.76.0-dev | Backend rename fails after VFS changes identity; subsequent operations use the wrong path. | Open; [10060](https://github.com/rclone/rclone/pull/10060) proposes a fix. | **Tested** for synchronous moves: [move_remote](../src/fs.rs) invalidates both parent listings. [Rejected and lost replies](#upload-races) exercise both backend outcomes. |
| [abraunegg 3822](https://github.com/abraunegg/onedrive/issues/3822) · 2.5.11-15-g70d0c18 | Rename a synced item to an invalid cloud name; monitor treats it as excluded and deletes the online copy. | [3833](https://github.com/abraunegg/onedrive/pull/3833) merged; separates invalid names from exclusions. | **Tested** for rejection of a synchronous file move to a free name. [Graph move_file](../src/graph.rs) requests a move; [injected rejection](#upload-races) preserves the source. No monitor exclusion step. |
| [rclone 7910](https://github.com/rclone/rclone/issues/7910) · 1.67.0-beta.7971.181ed5566 | SharePoint rejects creation of `Forms` at the drive root, blocking a copy. | Open; maintainer reproduced root failure and nested success. Automatic mapping discussed. | **Handled by design but unverified**: [reconcile_folder](../src/folders.rs) retains failed creations and children. [Check reserved names](#folder-recovery). |
| [rclone 3128](https://github.com/rclone/rclone/issues/3128) · 1.47.0 | OneDrive sync confuses a full-width colon with encoded punctuation and deletes remote entries. | [3148](https://github.com/rclone/rclone/pull/3148) merged; maintainer announced 1.50. | **Inapplicable** to this sync mechanism: [encoded_path](../src/graph.rs) escapes UTF-8 bytes per component. No punctuation substitution or mirror purge. |
| [abraunegg 3941](https://github.com/abraunegg/onedrive/issues/3941) and [3948](https://github.com/abraunegg/onedrive/issues/3948) · 2.5.11 and master | Rename before monitor processes directory creation; missing watch turns later moves into deletes and new uploads, losing identity. | Same sequence, reproduced again on upstream master. [3949](https://github.com/abraunegg/onedrive/pull/3949) registers the watch. | **Inapplicable**: [FUSE rename](../src/fs.rs) receives both names directly. No inotify pairing. |
| [abraunegg 3475](https://github.com/abraunegg/onedrive/issues/3475) · 2.5.7-11-g2f339c5 | Shared folder with `skip_dir` set to `.*`; sync reports contents as locally deleted. | [3476](https://github.com/abraunegg/onedrive/pull/3476) corrected shared-folder IDs in dry runs. Reported deletion plans do not establish actual cloud loss. | **Inapplicable**: [shared writes](../src/fs/shared/writes.rs) use explicit operations; no whole-tree deletion inference from skipped entries. |

## Hangs, resource use and sign-in

| Report / version | Trigger and impact | Upstream outcome | Local assessment and evidence |
| --- | --- | --- | --- |
| [onedriver 414](https://github.com/jstaf/onedriver/issues/414) · 0.14.1 | Flush closes a descriptor during concurrent open/stat; process crashes. | [415](https://github.com/jstaf/onedriver/pull/415) merged inode locking; maintainer lacked a unit reproduction. | **Handled by design but unverified**: ordinary reader [flush](../src/fs.rs) leaves references to release. [Exercise descriptor lifetime](#read-pressure). |
| [rclone 9900](https://github.com/rclone/rclone/issues/9900) · 1.75.1 | S3 VFS parallel cold read hangs during parent rename; similar WebDAV delete report. | Open; cross-backend lead. | **Handled by design but unverified**: [change_name](../src/fs.rs) checks open descendants. The [mount test](../tests/mount.rs) rejects a busy parent rename, without a stalled read. [Check liveness](#read-pressure). |
| [onedriver 49](https://github.com/jstaf/onedriver/issues/49) · ? | Media browsing and repeated opens reportedly lead to high memory use and OOM kills. | Open; no single established cause. | **Potential gap**: [read workers](../src/fs/reads.rs) and [range eviction tests](../tests/cache.rs) do not establish a process memory bound. [Measure repeated bursts](#read-pressure). |
| [abraunegg 3953](https://github.com/abraunegg/onedrive/issues/3953) · 2.5.12-11-g444b8fa1 | Monitor queues unsolicited acknowledgements until memory is exhausted. | [3954](https://github.com/abraunegg/onedrive/pull/3954) limits acknowledgements. | **Inapplicable**: [FUSE reads](../src/fs/reads.rs) have no inotify acknowledgement mailbox. |
| [rclone 4139](https://github.com/rclone/rclone/issues/4139) · 1.51.0 | Expired token without refresh credentials looks like a hang. | [5252](https://github.com/rclone/rclone/pull/5252) stops with reconnect guidance. | **Tested** for [missing refresh credentials](#sign-in-recovery) and [rejected refresh](../src/graph/renewal_tests.rs) (`invalid_grant`). |
| [onedriver 348](https://github.com/jstaf/onedriver/issues/348) · ? | Organization permits another client but blocks sign-in for this app. | Closed: approval can be per application. | **Handled by design but unverified**: [setup](setup.md) documents administrator approval and custom registration; [authority](../src/graph.rs) selects the tenant. No managed tenant exercised. |
| [abraunegg 4036](https://github.com/abraunegg/onedrive/issues/4036) · master | Interrupted refresh-token file overwrite could require sign-in again. | Open code-review finding. | **Inapplicable** to file truncation: [credentials](../src/credentials.rs) uses Secret Service or memory. `credential_rotation_and_tenant_isolation` uses a mock keyring. |

## Focused follow-ups

Use disposable local drives and fake Graph responses. Record operation order,
return codes and synthetic byte comparisons only.

### Upload races

[Upload race tests](../src/fs/upload_race_tests.rs) pause the first upload
before the local backend writes or after it writes but before acknowledgement.
Each test starts the namespace change during the pause, then checks the
mounted view, backend contents and reopened journal after orderly shutdown.

Run `cargo test --lib upload_race_tests` for these additional cases in the
same file. They call mount operations directly against a disposable drive.

- `empty_file_renamed_before_dispatch_uploads_only_the_new_name` journals a
  zero-byte creation and checks both backend names after shutdown.
- `queued_child_blocks_parent_rename_until_cancelled` verifies the saved
  bytes after refusal, unlinks the queued child, retries the parent rename
  and reopens the journal. The original upstream sequence stops at refusal.
- `rename_error_refreshes_both_parents_before_retry` primes two directories
  with a one-minute listing lifetime. A rejected move preserves the source.
  A timeout after commit exposes the destination; retry with the source
  absent returns `ENOENT` and preserves a later edit there. This exercises
  synchronous moves to a free name, outside the write-back queue. Graph
  transport retries and replacement of an existing destination are separate
  [recovery cases](https://github.com/ocdi/onedrive-fuse/issues/8).

### Folder renames and listing expiry

Follow-up on 2026-12-31 against `5ebe71a`. These tests use disposable local
directories and the mount's internal operations. They do not exercise live
Graph delta delivery or kernel FUSE caching.

- [abraunegg/onedrive #3810](https://github.com/abraunegg/onedrive/issues/3810)
  reported child deletion and re-upload after a populated folder moved online.
  [`remote_folder_rename_preserves_pending_edit_across_reconnect`](../src/fs/reconnect_tests.rs)
  queues an edit, moves the remote folder and reopens the journal for
  write-back. The edit stays pending when the old parent is missing and
  becomes a conflict when an unrelated file occupies the old path. Rescue
  recovers the exact edit after another restart. The moved files and any
  replacement retain their contents. No deletion remains queued.
- [rclone #10231](https://github.com/rclone/rclone/issues/10231) reported a
  stale listing resetting the append offset.
  [`delayed_listing_cannot_roll_back_append_offset`](../src/fs/upload_race_tests.rs)
  captures a listing during upload and releases it after publication.
  The refresh fails, both memory and disk retain the new size and version,
  and a second append using the reopened file's size preserves every byte.
- [rclone #10152](https://github.com/rclone/rclone/issues/10152) reported
  detached handles after directory cache expiry.
  [`open_handles_follow_rename_across_listing_expiry`](../src/fs/upload_race_tests.rs)
  expires and refreshes two listings with a reader and writer open. The file
  follows its rename with the same inode and both handles see the edit.
  Moving the parent returns `EBUSY` until close. The first move after close
  now succeeds even when child edits changed the folder version. Both inode
  numbers survive. A replacement at the old path still returns `ESTALE`.
  The [Graph loopback test](../src/graph/renewal_tests.rs)
  `folder_rename_conditions_on_current_version_of_same_folder` checks the
  current `If-Match` header and verifies that a later change stops the move.

### Folder recovery

Recovery [#8](https://github.com/ocdi/onedrive-fuse/issues/8): queue a child
under `/Forms`, return Graph `invalidRequest` on root folder creation, then
restart. Verify the child remains recoverable and no alternate name is
created. Use a successful nested creation as a control.

### Remote deletion

The two `remote_deletion_` [tests](../src/fs/reconnect_tests.rs) check that
refresh removes a stale entry from memory and disk after a cold read returns
`ENOENT`, and that a queued edit survives as a recoverable conflict across
restart. Neither recreates the deleted file. Graph HTTP 404 handling remains
a separate [recovery check](https://github.com/ocdi/onedrive-fuse/issues/8).

### Read pressure

Performance [#32](https://github.com/ocdi/onedrive-fuse/issues/32): stall a
range request, close a duplicate descriptor and stat the surviving one.
Attempt a parent rename and an unrelated listing under a deadline. Resume the
read and verify bytes and shutdown. Repeat preview bursts with cancellation;
compare peak and post-idle resident memory, queued reads and open descriptors.

### Sign-in recovery

Recovery [#8](https://github.com/ocdi/onedrive-fuse/issues/8):
the [upload recovery test](../src/graph/renewal_tests/upload_recovery.rs)
expires a mock session without a refresh token. It checks that the upload
returns sign-in guidance within two seconds without contacting the server.
After reopening the cache with a fresh mock login, the edit remains pending
until a manual retry uploads the original saved bytes.
