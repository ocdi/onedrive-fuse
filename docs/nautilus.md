# OneDrive status and actions in Nautilus

Starting with v0.2.0, GNOME Files (Nautilus) can show emblems beside
files in grid and list views. In list view, open
the column chooser and enable **OneDrive** to see the status in words.
Right-click a file or folder for the **OneDrive** menu.

To use the OneDrive Recycle Bin when deleting synced files, enable
[Skip Trash in GNOME Files](filesystem.md#skip-gnome-trash) on the mount.
This works without the extension. Files that have never synced have no
cloud copy to restore.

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
./update.sh --nautilus-only
```

This builds the [GTK conflict dialog](../gui/README.md#run-from-the-checkout)
and installs it alongside the provider and emblems for your user. Add
`--release` for an optimized build. The extension applies to all profiles.
Subsequent `./update.sh` runs refresh this user copy with the tray and the
selected mount service. `./update.sh --desktop-only` updates the tray and
extension without remounting. The updater leaves Files open.
Use `--service-only` to skip the desktop build, or run
`sh nautilus/install.sh` to install just the provider, emblems and any
existing debug helper without building GTK.

For a tar archive, run these commands from the extracted directory instead:

```sh
data=${XDG_DATA_HOME:-"$HOME/.local/share"}
icons=icons/hicolor/scalable/emblems
ext=nautilus-python/extensions
install -Dm644 -t "$data/$icons" share/$icons/onedrive-fuse-*.svg
install -Dm644 -t "$data/$ext" share/$ext/onedrive_fuse.py
install -Dm755 bin/onedrive-fuse-tray "$data/nautilus-python/onedrive-fuse-tray"
```

Use a matching mount binary. If you run a login service, [update its
executable](profiles.md#upgrade-an-installed-service). Wait for file
operations to finish, run `nautilus -q` to close Files, then reopen it.
The tray is optional. For package or tar upgrades, choose **Quit tray** and
reopen OneDrive Activity to use the updated conflict dialog there too.
A user-installed extension takes precedence over
the packaged version; remove the user copy when switching to a package.

## Right-click menu

Select up to 256 files or folders on one mount, then right-click and choose
**OneDrive**. Actions appear once Files receives local status. A mixed
selection across mounts or including local-only items has no menu. Longer
selections can hit a 32 KiB message limit; select the parent folder instead.

| Action | What happens |
| --- | --- |
| Always keep on this device | Download and pin files, including nested files. Completed pins [refresh automatically](cache.md#pin-files-for-offline-use) in one-minute batches when delta polling is enabled. Repeat to finish an interrupted pin. |
| Refresh offline copy | Check a directly pinned folder for new or changed files and download them now. |
| Pin separately | A parent pin already keeps this folder offline. Add a separate pin so it stays offline if you unpin the parent. |
| Unpin | Remove the explicit pins you selected. A parent pin still protects its children. Unpinned data is eligible for normal cache eviction. |
| Free up space | Verify the saved versions online, then discard eligible local file data and partial ranges. This leaves cloud files, directory listings and GNOME thumbnails in place. |
| Exclude from search indexing / Remove search exclusion | Manage one folder and its descendants in [selected folders mode](profiles.md#background-search-indexing). This leaves offline pins unchanged. |
| Share… | [Inspect access](sharing.md#inspect-and-add-access) and copy existing links for one synced item. On writable mounts, invite people or create a sharing link after review. |
| View online | Open the current OneDrive or SharePoint item at this path in the default browser. Select one item. No sharing link is created. |
| View Recycle Bin | Open the full online bin in your browser, where you can select items and choose **Restore**. |
| Recycle folder… | Confirm moving a single folder **and all its online contents** to the OneDrive Recycle Bin, including unseen and newly added files. |
| Resolve conflicts… | **Keep both**, **Overwrite online** with your version, or **Overwrite local** to discard your edit and use the OneDrive version. **Apply to all** covers only the remaining files in that review. Requires an online write-back mount and the matching GTK executable. |

If OneDrive status changes while the menu is open, Nautilus may ask you to
select the folders again before refreshing or pinning separately. This check
detects a replacement at the same path only if the cached status revision
already reflects the change.

**View Recycle Bin** is also available by right-clicking empty space inside
a mounted folder. It opens the [Personal bin](https://onedrive.live.com/recycle)
or the site bin for recognized work and SharePoint library URLs. The bin
can include items outside the mounted folder. Check which account is signed
in to your browser before restoring. The shortcut also works on read-only
online mounts and does not depend on `no_trash`.

**Recycle folder…** works on a writable, online Microsoft mount. It bypasses
GNOME Trash regardless of `no_trash`. The client checks the selected folder
and sends one conditional recycle request for the entire tree. This can
work even when [ordinary deletion](filesystem.md#remove-files-and-folders)
cannot recycle an empty directory. A confirmation expires after two minutes.
Close files and resolve pending changes first. The action refuses the mount
root, known shortcuts and their ancestors, local-only directories, explicitly
pinned folders or descendants, and folders inside GNOME Trash. You can
recycle an entire `.Trash` or `.Trash-<uid>` directory after reviewing an
extra warning. Its contents and restore records move together to the online
bin and disappear from GNOME Trash. If the request
fails, check **Sync status** and OneDrive before trying again.

**Free up space** checks the current online item ID, eTag and size for
each file. It skips open files, pending edits and moves, conflicts, pins,
and anything missing, changed or unverifiable online. A folder can contain
both eligible and protected files. Notifications report the amount freed
and skipped items. Close open files, wait for sync and retry if necessary.
To free a pinned file, first **Unpin** it at the pin's origin.

**Manage profiles → Sync status…** shows the selected path, scanning and file
progress for offline downloads. Each selected folder counts as one operation,
including all its descendants. An incomplete folder stays in the queue with
retry advice. Separate pins on subfolders remain in effect if you unpin
the parent. Offline downloads do not increase the unsynced edit count.

Downloads and verification run in the background. A pinned file may briefly
show a cloud after an online edit, until its new version finishes downloading.
Pinned data can exceed the cache limit. Check **Pinned offline** before
disconnecting. `cache stats` records the initial download and can still show
`downloaded` during a refresh. Offline mounts support **Unpin** for explicit pins
and changes to local search exclusions.
Use [conflict review](recovery.md#review-file-conflicts) to compare versions.
If the new name after **Keep both** hasn't appeared, press **F5**.

## Read the emblems

| Emblem | OneDrive column | Meaning |
| --- | --- | --- |
| Blue cloud | Needs download | No file data for the listed versions is cached. |
| Crossed-out cloud | Unavailable offline | The file or folder contents need a download. The blue cloud returns when the mount reconnects. |
| White down arrow on blue | Downloading for offline use | The selected folder is being scanned or downloaded, or this file is transferring. Check **Manage profiles → Sync status…** for progress. |
| Half-blue circle | Partially downloaded | Some bytes or files are on this computer and some still need downloading. |
| Half-blue circle | Some downloaded · rest unknown | Some files are cached, but the rest of the tree cannot be verified. |
| Green check in a ring | Fully downloaded / Empty file | All bytes are available locally. Unpinned data can be evicted. |
| White check on solid green | Pinned offline | A pin protects this complete copy against eviction, even while other files in the folder are downloading. |
| Question mark | Availability unknown / Pinned snapshot · contents unknown | The folder is known, but its full contents cannot be verified. |
| Pencil | Editing | The mount has recorded a local edit. |
| Circular arrow | Pending sync | A file, folder or move is waiting for confirmation, possibly offline. |
| Orange padlock | Locked online | OneDrive refused an upload. Close the online document to release the lock. [Write-back retries automatically](filesystem.md#background-uploads). |
| Red exclamation mark | Conflict / Interrupted edit | Check [recovery options](recovery.md) before editing further. |
| Disk | Local only | This directory is excluded from OneDrive. |
| Purple people | Shared | Graph reports sharing on an item in this drive. This flag alone doesn't identify who shared it. |
| Teal person with inward arrow | Shared with me | A [shortcut to another drive](sharing.md) or an item inside it. Files may add its own symlink arrow to the shortcut. |

Sharing also appears in **Properties → OneDrive** for a single item.
The absence of an emblem does not establish that a file is private.
The availability or sync emblem stays visible alongside the sharing emblem.
Incoming files show a green check when all bytes of the current version are
cached. **Fully downloaded** still requires online permission checks for
shared files. Other incoming items show a cloud. While disconnected, the
crossed-out cloud takes precedence. The sharing emblem stays visible.
Properties shows the shared folder name and owner when known. Microsoft
checks your permission to edit each item when you save. Cache
actions are unavailable on incoming items.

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
cloud to a partial circle or check. Only an explicit
[menu action](adr/0006-nautilus-actions.md) requests changes from the mount.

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
See the [preview measurements and cache policy](adr/0004-free-space-previews.md).

## Video optimisation rules

If browsing camera folders triggers downloads, try **Settings → General →
Install video optimisation rules** in OneDrive Activity. This optional
setting lets Files recognise video sidecars by name. It matches five digits
followed by `.MTS.idx`, and names like `20000101_120000.cont`, `.iis` or
`.tmb` with eight digits, an underscore and six digits. Matching ignores
case. Other `.idx` files and the videos themselves are unaffected.

This changes the file type and can affect which app opens matching files
anywhere on your desktop, including local folders. Apps can still read
files for previews or playback. Directory listing times can still depend
on OneDrive.

The checkbox installs or removes a per-user MIME package immediately using
`update-mime-database` from `shared-mime-info`. Reopen Files if it still
shows the old type. Untick the box before uninstalling the app to remove
the rules.

The checkbox shows whether the rules file is installed. If the app exits
while updating file types, the desktop cache may still use the previous
rules. To finish removing them, enable the checkbox if needed, then
disable it and wait for the update to finish before uninstalling.

## Experimental OneDrive thumbnails

Open **Configure profile… → Storage and startup**, enable **OneDrive thumbnails
in Files and Dolphin**, then apply now or save for the next mount. The same switch supports GNOME
Files and [KDE Dolphin](dolphin.md#preview-reads-in-dolphin). For one online session,
use `onedrive-fuse mount --cloud-thumbnails`. The option is off by default.
It requires a private `XDG_RUNTIME_DIR` and permission to mount a second
read-only FUSE filesystem there. No Nautilus extension is required.

If only one thumbnail size fails its directory or recovery checks, the
other size remains available. If preview setup fails entirely, the
main mount continues without OneDrive
thumbnails and prints a warning to standard error (the journal for a
login service). Files and Dolphin can then download originals for previews. Check
the runtime and thumbnail cache permissions and FUSE availability,
then remount to retry. The saved preference stays enabled.

When listing a folder, the client requests thumbnail information alongside
the children (`$expand=thumbnails`). This covers documents, videos, photos
and any other file for which OneDrive advertises a usable preview. Only
availability is saved with the directory listing. Signed links are kept
in memory for reuse for up to two minutes. If an expanded page request
fails, the client discards partial results and retries from page one
without expansion, except for authentication issues or server backoff.
Files without preview information in this fallback listing are skipped
until a normal folder refresh.

Older cached listings may lack preview information. For JPEG, PNG, HEIC,
HEIF, WebP and MP4 files (any extension case), the client offers a temporary
link and checks with OneDrive when the desktop opens it. This avoids
waiting for a folder refresh. If the listing already reports that a file
has no usable preview, the client skips it. Other formats with unknown
availability need a listing refresh.

When a file manager asks for a non-hidden, versioned file's metadata,
the client offers temporary links for missing entries in the `normal`
and `large` directories under `$XDG_CACHE_HOME/thumbnails` (normally
`~/.cache/thumbnails`). Each size loads independently when opened.
The client writes PNGs up to 128 pixels for `normal` and 256 for `large`.
It skips `large` when an `x-large` or `xx-large` entry already exists.

**Maximum pending thumbnails** limits outstanding links across the
mount, including both sizes and alternate URI spellings. The most
recently opened size gets priority; initially this is `normal` on KDE
and `large` elsewhere. With room for at least two links, the client
tries to keep one link at the other size to detect zoom changes.
For filenames with semicolons, the client also
prioritizes the URI spelling used by the active file manager.
Change the limit in **Storage and startup**, set `thumbnail_limit = 10000`
in the profile, or use `mount --cloud-thumbnails --thumbnail-limit 10000`
for one session (1–65,535). Older unopened links can be evicted to make
room for a newly browsed folder. Files also inspects subfolders to count
their contents, so the client gives recently used parent previews priority.
Another file lookup can restore an evicted link as you scroll.
Higher limits use more memory. Completed PNGs are managed by the desktop.

Listing and `stat` alone fetch no preview images. Opening a link requests
the medium preview (or small or large if necessary) and checks the file
version. The client accepts JPEG or PNG preview images regardless of
the original file format. Up to three
requests can run concurrently. A successful fetch writes a private PNG
and atomically renames it over the link. A normal unmount removes pending
links owned by that mount. A crash, a full cache filesystem or lock
contention during cleanup can leave dangling links. If a crash
interrupts replacement of a desktop PNG, the next thumbnail-enabled mount
checks both `normal` and `large` for interrupted operations and restores displaced
PNGs unless a newer desktop entry has appeared. This requires hard links
and file locking in the thumbnail cache. Recovery skips busy entries
until a later mount. Clearing the cache also removes
the recovery files.

Before downgrading to a client that only supports `large` after an
interrupted mount, stop other thumbnail-enabled OneDrive mounts so
recovery can lock the cache. Remount once with the current client and
thumbnails enabled. Check for cache warnings, then unmount normally. Older clients
cannot recover displaced `normal` previews. If recovery fails, you can
discard the affected previews using desktop cache cleanup; this may
also remove unrelated thumbnails and cause fresh downloads.

This also works inside shared folder shortcuts. The client checks the
shortcut before and after fetching a preview, obtains a fresh preview URL
from the owner's folder and checks the file identity, version and size.
Completed previews can remain in the desktop cache after access is revoked.
The first shortcut in name order gets priority. Alternate shortcuts (up
to two) and the resolved path use spare slots only.

The profile window shows thumbnail bytes separately from
file downloads after the first preview transfer. This total covers preview
response bodies for the current mount, excluding listing metadata.

**Browsing can still download data.** Files may request offscreen
thumbnails, inspect the original to identify its type, or generate its own
thumbnail when no preview is available. Existing cache entries,
local-only directories and offline mounts use normal
desktop behavior. See the [timing experiment](gnome-reads.md#when-must-the-entry-exist).

The desktop names each PNG with the lowercase MD5 of the original's
absolute, URI-escaped `file://` address plus `.png`. The PNG also contains
the URI, modification time and size. Moving or renaming a file changes
the cache key. **Free up space**, clearing the OneDrive cache and
unmounting all leave completed thumbnails in the desktop cache.

GNOME Settings Daemon [periodically cleans the shared cache](https://gitlab.gnome.org/GNOME/gnome-settings-daemon/-/blob/51.0/plugins/housekeeping/gsd-housekeeping-manager.c).
It removes old entries, then the least recently accessed entries if the
cache is too large. These are cleanup targets across applications; usage
can temporarily exceed them. Check the limits in MiB and days:

```sh
gsettings get org.gnome.desktop.thumbnail-cache maximum-size
gsettings get org.gnome.desktop.thumbnail-cache maximum-age
du -sh "${XDG_CACHE_HOME:-$HOME/.cache}/thumbnails"
```
