# Linux OneDrive client regression audit

Search date: 2026-12-28. Local baseline: `4bfe92f` plus the regression tests
below. Scope: [#33](https://github.com/ocdi/onedrive-fuse/issues/33).

Local tests cover writing through a rename, [rename and unlink during a first
upload](#upload-races), and [remote deletion](#remote-deletion). Lost rename
responses and queued children of renamed directories still need coverage.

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
| [rclone 6809](https://github.com/rclone/rclone/issues/6809) · 1.61.1 | Rename then remove a directory before delayed uploads start; children still appear online. | [Updated queued paths](https://github.com/rclone/rclone/commit/fdfecb9eb8dff71cb7cda457b1f7f389953524aa), announced for 1.62. | **Potential gap**: [try_local_move](../src/fs.rs) and pending descendants. [Check queued children](#upload-races) before dispatch. |
| [rclone 10059](https://github.com/rclone/rclone/issues/10059) · 1.76.0-dev | Backend rename fails after VFS changes identity; subsequent operations use the wrong path. | Open; [10060](https://github.com/rclone/rclone/pull/10060) proposes a fix. | **Handled by design but unverified**: [move_remote](../src/fs.rs) clears both parent listings and checks the drive result before relocating inodes. [Test lost replies](#upload-races). |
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

Recovery [#8](https://github.com/ocdi/onedrive-fuse/issues/8): for rejected
operations verify the original remains recoverable. Drop a successful rename response and
check that retry cannot overwrite an unrelated replacement. Separately queue
`a/note`, rename `a` to `b`, remove the child and directory before dispatch,
then drain and check both prefixes for unexpected uploads.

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
