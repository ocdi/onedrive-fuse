# OneDrive in KDE Dolphin

The optional Linux integration targets **Dolphin 26.08 (KDE Frameworks
6.29, Qt 6.11)**. It consists of a KIO overlay plugin, a file action
plugin and the `onedrive-fuse-baloo` search helper. Install them alongside a matching `onedrive-fuse` mount. No
additional sign-in or permissions are needed.

## Install from source

The standard packages do not include the plugins. From the repository
root, on a Debian or Ubuntu system with KDE Frameworks 6:

```sh
sudo apt install build-essential pkg-config python3 dbus-daemon qt6-base-dev qt6-base-dev-tools qmake6 libkf6kio-dev libkf6coreaddons-dev libkf6config-dev
make -C dolphin
make -C dolphin check
sudo make -C dolphin install
```

Restart Dolphin completely, including any background process. Check
**Configure Dolphin → Context Menu → OneDrive FUSE** if the menu is
disabled. The optional `onedrive-fuse-tray` executable must be on Dolphin's
`PATH` for conflict review. The tray need not be running.

For an isolated preview without installing into the system, close Dolphin,
stage the plugins and start a new process from the repository root:

```sh
stage="$PWD/target/dolphin-preview"
make -C dolphin install DESTDIR="$stage"
QT_PLUGIN_PATH="$stage$(qmake6 -query QT_INSTALL_PLUGINS)${QT_PLUGIN_PATH:+:$QT_PLUGIN_PATH}" \
XDG_DATA_DIRS="$stage/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}" \
dolphin --new-window
```

Close this instance to stop using the preview. For a system installation,
run `sudo make -C dolphin uninstall` from the checkout and restart Dolphin.
This removes the two plugins, their Dolphin-specific icons and the search helper.
Packagers can [stage a separate package](../packaging/README.md).

## Check availability

Right-click an item and open **OneDrive**. The first menu entry gives the
status in words. Activate it to read the text in a dialog. For multiple
items, **Show status** lists each name and its status.

| Online only | After choosing Always keep on this device |
| --- | --- |
| ![Dolphin shows a blue cloud and the option to keep Notes.txt offline](images/dolphin-online.png) | ![Dolphin shows a solid green check and the Unpin option for Notes.txt](images/dolphin-pinned.png) |

| Emblem | Meaning |
| --- | --- |
| Cloud | Online only; opening the file requires a download. |
| Crossed-out cloud | Unavailable offline. The file or folder contents need a download. The cloud returns when the mount reconnects. |
| Outlined check | Fully downloaded or empty. Cached copies can be evicted. |
| Solid check | Pinned offline. A pin covers a snapshot. |
| Partial or question mark | Some content is missing or the mount cannot verify the whole folder. |
| Download arrow | Downloading for offline use. |
| Pending or lock | A local change awaits sync or the remote item is locked. |
| Warning | Interrupted edit or conflict. Read the text before taking action. |

The mount computes availability from its [local snapshots](adr/0003-folder-availability.md).
Overlay requests never read file contents or call Graph. Dolphin's own
previews can still open files. The plugin batches names by directory and
checks revisions about once a second for up to 48 recent directories
(every 30 seconds after 30 seconds of inactivity),
tracking up to 50,000 distinct names per directory. If a directory drops
out of the 48 most recent, reopen it or press **F5** to resume tracking.
If a retained directory reaches the name limit, new names stay unmarked
until the directory drops out or you restart Dolphin. **F5** does not
reset this limit. Missing status leaves the icon unmarked.

## Preview reads in Dolphin

Enable **OneDrive thumbnails in Files and Dolphin** under **Storage
settings…** and remount. The experimental [thumbnail provider](nautilus.md#experimental-onedrive-thumbnails)
works independently of the Dolphin plugins. It offers `thumbnails/normal`
for default zoom and `thumbnails/large` for larger icons. Changing zoom
may fetch a second preview. Both sizes count toward the pending link limit.
If the cache lacks a usable preview, Dolphin may read the original.

### Measurements

We tested Dolphin 26.08.1 with KIO 6.29 and KIO Extras 26.08.1 in a
private Xvfb and D-Bus session. The table compares the earlier GNOME-only
provider with experiments that offered one cache size at a time.

For [#39](https://github.com/ocdi/onedrive-fuse/issues/39), we opened a
fresh FUSE mount of three JPEGs and three PNGs (640 × 480, 968,616 bytes
total) per run. Each had a synthetic magenta preview distinct from the
striped original. We used a 64 MiB content cache, empty desktop cache,
Icons view, single-scale display and six seconds per run. We counted
successful preview requests and original bytes fetched from the synthetic
drive, checked the displayed images and traced filesystem calls. No
OneDrive account or Dolphin overlay plugin was involved.

| Icons view `PreviewSize` | Offered cache entries | Previews used | Original bytes |
| --- | --- | ---: | ---: |
| 80 | None | 0/6 | 968,616 |
| Default or 80 | Earlier `large` | 0/6 | 968,616 |
| 128 or 192 | Earlier `large` | 5/6 | 270,617 |
| 80 | Test `normal` | 5/6 | 270,617 |
| Default | Test `normal`, literal semicolon | 6/6 | 0 |
| 128 | Test `normal`, literal semicolon | 0/6 | 968,616 |
| 192 or 256 | Test `large`, literal semicolon | 6/6 | 0 |

The remaining miss in the 5/6 runs was `other;.png`. Traced cache
filenames matched the MD5 of a `file://` URI with a literal `;`, while
GLib uses `%3B`. A JPEG with a space, `#` and `é` worked in both cases.
The test variants changed only the disposable provider's cache directory
or URI spelling.

With both sizes and URI spellings enabled together, Dolphin opened all
six previews at default zoom and at 192 pixels, reading zero original
bytes. A second fixture with 11 images, including brackets, literal
`%3B` and apostrophes, produced 11 previews and zero original bytes
at default zoom and at 80, 128 and 256 pixels.

At 192 pixels the 11-image fixture produced all 11 previews in seven
cold runs. In six runs Dolphin also read one complete 270,617-byte PNG.
In the first trace a separate thread opened the original before the
thumbnail cache lookup for that file. Moving the pointer to the corner
of the virtual display did not prevent the read in three repeat runs.
The reason for that extra read is unknown. Other display scales, file
types and live Graph latency were not measured.

## Manage files

Select up to 256 items in one directory on an owned OneDrive mount.
KIO can hide file action plugins when files and folders are selected
together. Select files and folders separately if the menu is missing.
The plugins check the mount ID, device and socket owner, following the
[desktop status protocol](adr/0001-nautilus-status.md). Different profiles,
nested mounts and selections spanning directories are kept separate.
Local-only and shared shortcut selections have no management actions.
If the mount cannot report a selected item's status, the menu withholds
management actions for that selection. This includes ordinary entries
when `--ttl 0` disables cached listings.

- **Always keep on this device** downloads an offline snapshot.
  The mount saves the request after verifying the selected item, before
  listing its children. If an ancestor listing fails before that point,
  select the folder and retry. For a saved request, choose the same action
  in Dolphin on the original item or [remount online with delta polling](cache.md).
  A green check can appear before the mount finishes recording completion.
  Older clients skip these pending requests
  and may display them as complete. Finish or cancel pending downloads
  before downgrading.
- **Refresh offline copy** checks a directly pinned folder for new or changed files.
- **Pin separately** keeps a folder offline even if you later unpin its parent.
- **Unpin** removes explicit pins. A parent pin still applies.
- **Exclude from search indexing** and **Remove search exclusion** manage
  one folder in [selected folders mode](profiles.md#background-search-indexing).
  These actions and **Unpin** are available offline.
- **Free up space** asks the mount to verify saved versions before removing
  local copies. Open, pinned, unsynced or unverified files stay protected.
- **View online** opens a supported OneDrive or SharePoint page for one item.
- **Resolve conflicts…** opens the existing [conflict review](recovery.md)
  for conflicting items.

An action applies to eligible entries in the selection. If the mount or
selection changes, reopen the menu. For a selection exceeding the 32 KiB
request limit, choose fewer items. If the service is unavailable, ordinary
file browsing still works.

## Tests

You can test without installing Plasma or signing in. The **Test Dolphin
plugins** GitHub Actions workflow runs `make -C dolphin check` in an Ubuntu
container. With the development packages above you can also run the same
command locally, without installing the plugins. It loads both plugins
offscreen and exercises a
10,000-item directory, revision changes, service loss, mount boundaries
and menu eligibility. With `/dev/fuse`, `fusermount3` and Python 3 available,
also run `cargo build --locked` and `make -C dolphin check-mount`. This
creates a temporary `--local` mount and exercises KIO plugin discovery,
a 256-item status dialog, the actual menu and
badge changes through pin, unpin and free-space operations. Neither test
uses a Microsoft account.
