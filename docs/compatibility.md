# Application compatibility on Linux

**Use OneDrive Preview to check a spreadsheet while it’s open locally.**
Opening the same file in Excel for the web can change it even if you make
no edits. Your next local save may then trigger a conflict.

## Office apps tested with OneDrive

| Application | Workflow | Result in live tests |
| --- | --- | --- |
| ONLYOFFICE Desktop Editors | Save a DOCX while it stays open | **Passed.** Five saves about 15 seconds apart and a burst of rapid saves uploaded during editing. Online and local copies matched. The lock file disappeared on close. |
| ONLYOFFICE Spreadsheet Editor | Save an XLSX while it stays open and check it in Excel for the web | **Limited.** Before XLSX save detection was added, Sync status stayed at **Editing** after a local save. Opening the workbook in Excel for the web without deliberate edits also led to a conflict. |
| LibreOffice | Save As and lock file cleanup | **Passed.** Save As worked as expected. No lock files remained after closing the documents. |
| LibreOffice Writer | Save repeatedly and recover from an online lock | **Passed.** Version history matched completed uploads after spaced and rapid saves. Uploads resumed after OneDrive reported a lock. |
| LibreOffice Calc | Save an XLSX and check it online | **Passed.** OneDrive Preview worked while Calc stayed open. Closing Calc before opening the workbook online also worked. After closing the online session, we reopened the file locally and saved another edit successfully. |
| LibreOffice Calc | Keep the XLSX open locally and open it in Excel for the web | **Limited.** The next local save conflicted with the online version for both blank and populated workbooks. Calc also reported a shared access error in one test. |

With [write-back](filesystem.md), several quick saves can share one upload.
When checking version history, compare it with **Sync status → Completed**.
You may see fewer versions than the number of times you pressed Ctrl+S.

## When an ONLYOFFICE file stays at Editing

Pilvora checks for [completed DOCX, XLSX and PPTX saves](filesystem.md)
while the file is open. The new XLSX and PPTX checks have been tested on a
local mount. Live OneDrive verification is pending for both.
If **Sync status** still shows **Editing** after you save, close the file
and check **Completed** before opening it elsewhere. **Sync Now** cannot
force an unfinished write to upload.

## Why Pilvora can report a conflict after an online check

In a test with LibreOffice Calc 26.8.2.2, the first OneDrive download matched
the original XLSX byte for byte. After we opened it in Excel for the web
without editing it, the file grew from 5,243 to 6,874 bytes. The value in A1
stayed the same, but Excel changed the default row height, column width and
calculation settings. The workbook contained no formulas.

An empty workbook from ONLYOFFICE 10.0.0.169 also changed after opening
in Excel for the web. Both copies had no cells, but the file shrank from
8,293 to 5,706 bytes. Excel rewrote all nine shared XML parts and removed
one theme file.

After we entered `Edit` in A1, we reopened that workbook twice in Excel for
the web without making further edits. The first reopen changed calculation
settings and the modification timestamp. A1 still contained `Edit`. The
next download was byte-for-byte identical to the previous one.

This workbook stopped changing, but other workbooks may behave differently.
Even when the cells look unchanged, Pilvora can flag a conflict to protect
both versions if you save locally after Excel has rewritten the online file.

If you need to use Excel for the web, save and close the local workbook first.
Wait for the upload to finish, then open the workbook online. Close the online session and
let Pilvora pick up the latest version before reopening it locally.

If **Sync status** already shows a conflict, [review both copies](recovery.md#review-file-conflicts).
Choose **Keep both** if you’re unsure which changes to keep.

## Text editors tested with OneDrive

| Application | Workflow | Result in live tests |
| --- | --- | --- |
| VS Code | Edit an open file in the OneDrive web editor | **Passed with a delay.** The remote change took some time to arrive. When we returned focus to VS Code, it reloaded the updated contents. |
| VS Code | Resolve competing local and online edits | **Passed.** Choosing **Keep both** preserved the expected edits. |
| GNOME Text Editor | Rename an open file, then save from the original editor window | **Passed.** The editor warned “File has changed on disk”. Saving recreated the original filename on both the Pilvora mount and a regular local folder. |

To keep editing under the new name, save and close the file before renaming
it, then reopen the renamed file.

## Obsidian vaults

**Rapid renames passed on retest.**
Obsidian reopened the test vault successfully. We could no longer reproduce the
confusion around the original `Untitled.md` name while typing a new title.
The cause of the earlier behaviour remains unconfirmed.

Give notes in the same folder distinct titles. In a separate test,
`Hello.md` and `hello.md` caused a OneDrive move conflict. Pilvora now
[checks for known name collisions](filesystem.md#rename-and-replace-files)
before queuing a rename. You can still change the capitalization of a
single note.

## KeePassXC databases

**Limited across devices.** In repeated tests, including with Pilvora 0.8.0,
KeePassXC reloaded the database successfully once Pilvora detected the
remote update. Saving before detection caused a conflict.

When switching devices, wait for the upload to finish on the first device.
On the second, confirm that KeePassXC shows the latest change before editing.
[Remote change detection](cache.md#directory-refresh) can take time even
after an upload completes. These tests did not cover crash recovery.

## VLC video playback

**Use Balanced, the default video download setting.** In earlier VLC tests,
partial reads were too slow for usable playback. With Balanced, Pilvora
downloads the whole video when VLC first reads it. Playback can take time
to start, especially for large videos. Once downloaded, VLC can seek locally.

If playback is slow, check [Video downloads and cache limits](cache.md#how-reads-use-the-cache).
Conservative mode uses partial reads. Pilvora also falls back to partial
reads if the cache is disabled, the video exceeds the cache limit or there
isn’t enough disk space for the download.

## GIMP

**Saving, exporting and reopening passed.** GIMP saved the project and
exported an image to the OneDrive mount without errors. The saved project
reopened successfully.

## Git repositories

**Staging and committing passed with a performance caveat.** On a live
OneDrive write-back mount with `.git` syncing, we copied a tracked folder
of 20 files, immediately ran `git add .` and committed the copy. We repeated
this while earlier uploads were still running. Staging and committing were
more consistent on the development build, though slower than on a native
filesystem. Git can still pause while Pilvora refreshes a directory listing.

For frequent development, consider keeping Git history local. Before
running `git init`, add `.git` to the profile’s
[`local_only` list](cache.md#local-only-directories) and remount. This
applies to new directories throughout the profile. Existing synced
repositories keep syncing. **Back up your history separately** or push
your commits to a Git remote. OneDrive won’t receive a local-only `.git`
directory.

The live test covered one working copy on one computer. We haven’t verified
the repository independently after a OneDrive remount or tested concurrent
Git operations from multiple computers.

## Test another application

These results cover the workflows above. Live checks for Save As in ONLYOFFICE,
reopening after a remount and offline recovery are still pending.

1. Use a disposable document in a test account. Record the application and Pilvora versions, desktop, account type and mount mode.
2. Save a few distinct edits, waiting for each upload to finish. Then make several quick saves. Check whether uploads finish while the document is open.
3. Close the application and check for leftover lock or temporary files. Compare a separate OneDrive download with the expected contents.
4. Reopen the document after remounting the test drive. Try Save As and verify that the original stays unchanged.

[Report your results or read the test notes on GitHub](https://github.com/ocdi/pilvora/issues/36).
Include the steps and expected and observed results. Leave out personal paths,
account details and sharing links.
