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

The `.deb`, RPM and Arch packages install the extension and its colored
emblems system-wide. From a source checkout, run this in the repository
root as your desktop user:

```sh
sh nautilus/install.sh
```

For a tar archive, run these commands from the extracted directory instead:

```sh
data=${XDG_DATA_HOME:-"$HOME/.local/share"}
icons=icons/hicolor/scalable/emblems
ext=nautilus-python/extensions
install -Dm644 -t "$data/$icons" share/$icons/onedrive-fuse-*.svg
install -Dm644 -t "$data/$ext" share/$ext/onedrive_fuse.py
```

Use a matching mount binary. If you run a login service, [update its
executable](profiles.md#upgrade-an-installed-service). Wait for file
operations to finish, run `nautilus -q` to close Files, then reopen it.
The tray is optional. A user-installed extension takes precedence over
the packaged version; remove the user copy when switching to a package.

## Read the emblems

| Emblem | OneDrive column | Meaning |
| --- | --- | --- |
| Blue cloud | Needs download | No file data for the listed versions is cached. |
| Half-blue circle | Partially downloaded | Some bytes or files are on this computer and some still need downloading. |
| Half-blue circle | Some downloaded · rest unknown | Some files are cached, but the rest of the tree cannot be verified. |
| Green check in a ring | Fully downloaded / Empty file | All bytes are available locally. Unpinned data can be evicted. |
| White check on solid green | Pinned offline | A completed pin protects the downloaded copies against eviction. |
| Question mark | Availability unknown / Pinned snapshot · contents unknown | The folder is known, but its full contents cannot be verified. |
| Pencil | Editing | The mount has recorded a local edit. |
| Circular arrow | Pending sync | A file, folder or move is waiting for confirmation, possibly offline. |
| Red exclamation mark | Conflict / Interrupted edit | Check [recovery options](recovery.md) before editing further. |
| Disk | Local only | This directory is excluded from OneDrive. |

Folder badges summarize the [whole tree visible to the mount](adr/0003-folder-availability.md)
using its last known listings. A green check includes all nested files.
Unvisited, invalidated or very large subfolders can leave availability
unknown. A pending edit or conflict inside a folder takes priority over
its download status. Offline, the badges describe the saved snapshot.

If the mount cannot supply a directory listing, its entries may have a
blank column. With `--ttl 0`, the mount skips persistent listings, so
cache badges are unavailable.
Use `onedrive-fuse status` to check outstanding work across the mount.

The extension batches new entries for 16 ms and checks for changes every
750 ms. Nautilus can request entries in separate batches and controls when
they appear and how much the icons are dimmed. Badges use
[local status only](adr/0001-nautilus-status.md). Nautilus itself can
list folders for item counts and read files for previews, changing a
cloud to a partial circle or check. Pinning and clearing space still use the
[cache commands](cache.md); this extension has no write actions.

## Why badges can appear late

[Nautilus 51 processes folder counts before extension information](https://github.com/GNOME/nautilus/blob/51.0.1/src/nautilus-directory-async.c#L3987-L4017).
To count items, Files can list each subfolder. On a cold mount each listing
may need a OneDrive request. This can delay the first badge even though
the badge lookup itself uses only local metadata.

If counts are slowing down browsing, go to **Preferences → Performance**
and set **Count Number of Files in Folders** to **Never**. This applies to
**all folders** in Files.
The equivalent commands on GNOME 51 are:

```sh
# Check the current value before changing it.
gsettings get org.gnome.nautilus.preferences show-directory-item-counts
gsettings set org.gnome.nautilus.preferences show-directory-item-counts 'never'
# To restore “On This Device Only”:
gsettings set org.gnome.nautilus.preferences show-directory-item-counts 'local-only'
```

## Why an online-only file can still have a preview

GNOME stores thumbnails separately from the OneDrive content cache.
Clearing unpinned content can leave a visible preview and a blue cloud
on the same file. The preview does not make the file available offline.
Changing a file, moving it, or losing its thumbnail can cause another
download the next time Files needs a preview.

Even with a cached thumbnail or previews disabled, Files can read the
start of a file to identify its type. This can leave a partial badge.
See the [preview measurements and proposed cache policy](adr/0004-free-space-previews.md).
