# Recover unsynced changes

**Keep the profile's state directory.** Unsynced files take precedence over
the cloud version in the mount and are protected from eviction. A failed
upload can block further writes. Some applications ignore errors on close.

1. Check `onedrive-fuse status` while the mount is running. If uploads are
   active, follow them with `onedrive-fuse status --watch`.
2. Close files, leave mounted directories and stop the mount. Use
   `onedrive-fuse service stop` for a service or Ctrl+C for a foreground
   mount. Wait for the client to exit, then check `status` again.
3. Use the **same profile, state directory and mounted folder** throughout
   recovery. The examples use a default profile with saved settings. For a
   named profile, use e.g. `onedrive-fuse --profile work status` and include
   `--profile work` on every command. Repeat any custom `--state` option.

## Read the journal

| State | Meaning and next step |
| --- | --- |
| `editing` | A writable handle is open. Close the application and recheck. |
| `queued` | Saved locally. Let write-back finish or [retry online](#retry-online). |
| `pending` | An upload is in progress, failed or has an uncertain outcome. Once stopped, check the remote file and use `sync` to recheck its version. |
| `conflict` | The remote version changed or the name is taken. [Rescue the local copy](#rescue-a-file) before merging. |
| `interrupted` | An edit failed or the mount stopped during a write. Rescue and inspect the possibly partial file. |
| `folder-queued` / `folder-creating` | A new directory is waiting or being created. Children wait for their parent. |
| `folder-pending` | Creation failed or the outcome is uncertain. Retry online. |
| `folder-conflict` | A remote item blocks this branch. [Resolve the folder collision](#resolve-a-folder-collision). |

## Retry online

With the mount stopped and connectivity restored:

```sh
onedrive-fuse sync
onedrive-fuse status
```

`sync` requests write access. It checks pending folders parent first, then
retries `queued` and `pending` files. A clean result shows `0 unsynced file(s)`
and no outstanding folders. If you mounted with one-off options, repeat
the original tenant, drive ID and folder as applicable, for example
`onedrive-fuse sync --folder /FuseTest`. For the [local demo](development.md#try-a-local-mount),
use `onedrive-fuse --state "$demo/state" sync --local "$demo/remote"`.

After a crash, an online `--write --write-back` remount also resumes
queued saves and reconciles interrupted folder creations. Review any
file upload that was already in progress when the mount stopped.

Graph reads retry transient failures up to three times. Throttled requests
honor `Retry-After`; waits over 30 seconds are left for a later attempt.
After a lost chunk response the client checks the upload session before
resending. With remembered sign-in, Secret Service also stores session
URLs for uploads larger than one chunk. `sync --remember` can resume a
valid session if the local bytes and remote version are unchanged. Expired
sessions restart. `logout` removes the saved session URLs.

## Rescue a file

Use `rescue` with the mount stopped to **take a file out of the queue**.
Use the path shown by `status`, relative to the mounted folder. For example,
if the mount shows `~/OneDriveMount/notes.txt`, the first argument is
`/notes.txt`. Choose a new destination outside the mount and state directory.

```sh
onedrive-fuse rescue /notes.txt "$HOME/notes-recovered.txt"
onedrive-fuse status
```

`rescue` copies the local bytes to the destination and removes the journal
entry after the copy succeeds. It refuses to overwrite an existing file.
The remote version stays untouched. Remount, compare the versions and
merge the changes you want to keep. Refresh any affected
[offline pin](cache.md#pin-files-for-offline-use) before going offline.

## Resolve a folder collision

The client requests exclusive creation. If another device created an
ordinary directory with the exact name, it merges the remote listing with
the local tree. New files still require unused names.

A file, shortcut or different spelling at the folder's path blocks the
branch. Its children stay local. To continue the upload, move the conflicting
item on OneDrive, then run `sync` with the mount stopped.

To abandon a pending branch, copy out the files you need or use `rescue`
while unmounted. Confirm that you have the copies. In the write-back mount,
use `rmdir` on **empty, still-pending** directories, deepest first. Cancelling
a pending directory leaves remote items untouched. Check `status` first:
once a directory has synced, [removing it can recycle the remote folder](filesystem.md#remove-files-and-folders).

[Diagnostics](diagnostics.md) · [Back to the README](../README.md)
