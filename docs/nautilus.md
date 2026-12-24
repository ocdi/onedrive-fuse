# OneDrive status in Nautilus

**Available in development builds after v0.1.0.** GNOME Files (Nautilus)
can show emblems beside files in grid and list views. In list view, open
the column chooser and enable **OneDrive** to see the status in words.

## Enable the extension

Use Nautilus 43 or later and its Python extension loader. On Debian or
Ubuntu:

```sh
sudo apt install python3-nautilus
```

The `.deb`, RPM and Arch packages install the extension system-wide.
For a source checkout, run this from the repository root as your desktop
user. For a tar archive, use `share/nautilus-python/extensions/onedrive_fuse.py`
as the source instead.

```sh
install -Dm644 nautilus/onedrive_fuse.py \
    "${XDG_DATA_HOME:-$HOME/.local/share}/nautilus-python/extensions/onedrive_fuse.py"
```

Use a matching mount binary. If you run a login service, [update its
executable](profiles.md#upgrade-an-installed-service). Wait for file
operations to finish, run `nautilus -q` to close Files, then reopen it.
The tray is optional. A user-installed extension takes precedence over
the packaged version; remove the user copy when switching to a package.

## Read the emblems

| Emblem | OneDrive column | Meaning |
| --- | --- | --- |
| Cloud | Needs download | Some or all bytes still require connectivity. |
| Check | Cached / Empty file | All bytes are indexed locally or the file is empty. Unpinned data can be evicted. |
| Pin | Pinned | A complete copy of this version is protected from eviction. |
| Pin | Pinned snapshot | This folder was pinned. New or changed children may still need downloading. |
| Pencil | Editing | The mount has recorded a local edit. |
| Circular arrow | Pending sync | A file, folder or move is waiting for confirmation, possibly offline. |
| Warning | Conflict / Interrupted edit | Check [recovery options](recovery.md) before editing further. |
| Disk | Local only | This directory is excluded from OneDrive. |

An ordinary folder has no badge summarizing its children. An unavailable
or invalidated listing can also leave the column blank. With `--ttl 0`,
the mount skips persistent listings, so cache badges are unavailable.
Use `onedrive-fuse status` to check outstanding work across the mount.

The extension batches visible entries by directory and normally refreshes
every two seconds. It uses [local status only](adr/0001-nautilus-status.md).
Nautilus itself may read files for thumbnails and previews. A read can
turn a cloud into a check. Pinning and clearing space still use the
[cache commands](cache.md); this extension has no write actions.
