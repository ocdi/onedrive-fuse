# Pilvora desktop app for Linux

This companion uses `ksni` (StatusNotifierItem over D-Bus) for the panel menu
and GTK 4 for the desktop windows. It runs independently of the FUSE processes.
**Quit tray** leaves your mounts running.

## Run from the checkout

In addition to the [client build requirements](../docs/development.md#build-the-client),
install GTK 4.8 or newer with development files, `pkg-config` and `xdg-utils`.
On Debian or Ubuntu the GTK package is `libgtk-4-dev`. Run as your regular
desktop user in a Wayland or X11 session. From the repository root:

```sh
cargo build --locked
cargo run --locked --manifest-path gui/Cargo.toml
```

Click the cloud to open **Sync status**. Right-click for the menu. Some
panels always show a menu; choose **Sync status…** there. With multiple
local sync journals, **All profiles** combines activity and labels each entry
with its profile. Select a profile below the title bar to focus on it or
review all its conflicts. With one journal, the selector stays hidden.
Renames show the old filename below the new path. Moves between folders
show the original path relative to the mounted folder. If no profile has a local
sync journal yet, the cloud opens **Manage profiles** instead.

Choose **Manage profiles** for account setup, service controls and settings,
or pass `-- --show` to `cargo run`. Running the app again opens the existing
window. With a tray, closing the window hides it. Without a tray, the window
opens automatically and closing it quits the app.

Choose **Sync status…** on a profile in **Manage profiles** to see conflicts, offline
downloads, uploads, folder creations, moves and deletes. The list updates
about once a second. Items needing attention stay above a scrolling list
of active transfers, up to 500 pending items and recent history, newest first.
Stay at the top to follow new entries. Scroll down to browse older activity
without jumping back to the top when a download arrives.
Files of 1 MiB or more show a thin progress bar during sequential transfers.
Seeking into a file shows a partial read without a percentage.

By default, a small window shows the filename, percentage and byte counts
for the oldest eligible full download after two seconds. Open **Manage
profiles → Sync status…** for the profile’s activity. The window disappears
when no eligible downloads remain. Downloads needed to save an ordinary
file skip the window. Opening a shared file for editing can still trigger it.
Range reads and cloud thumbnail requests
stay quiet. A video preview that triggers a full download can still appear.
Choose **×** to dismiss just that download and let it continue. **Cancel**
stops the current transfer at the next download checkpoint. A pending
network request may take time to return. The app opening the file may
report a read error. To prevent automatic retries, the mount blocks new
downloads of that file by the same process for three seconds. Other apps
can still open it immediately. Later opens and offline sync can start new
downloads. Cancellation leaves the cloud file and existing verified ranges
intact. Older mounts don't offer **Cancel**.
Turn this off in **Settings → General → Show download progress after two seconds**.
Both the mount and tray need to be updated for this feature.

### Position the download window on GNOME

The optional **Pilvora Download Placement** extension places the window
below the top-right panel on the primary monitor. On Wayland, GNOME Shell
controls the position of desktop windows. Without the extension the popup
still works, and the desktop chooses its position.

Debian, RPM and Arch packages install the extension system-wide. For a
source checkout, run `./update.sh --gnome-only` to install it for your
user without rebuilding or restarting anything. A user copy takes
precedence over the system package. Disable the old
`onedrive-download@ocdi.github.io` extension when switching from OneDrive Fuse.

Sign out and back in, then run `gnome-extensions enable pilvora-download@ocdi.github.io`.
Disable it with `gnome-extensions disable pilvora-download@ocdi.github.io`.

### Sync status history

Pending rows show when the current state began. **All activity** shows
partial downloads with a half-filled circle. Once the ranges fetched or
read from cache cover the whole version, Sync status replaces its partial row
with the green Nautilus checkmark and the completion time. **Partial read**
counts distinct bytes delivered by the mount. **Fetched** counts successful
remote reads in that session, including read-ahead and repeated ranges.
It can exceed the total or be zero when a cached read completes a preview.
The size next to the time is the file size or pinned snapshot total; a dash
means the size is unavailable. **Completed** hides partial and pending work.
History keeps the latest 100 entries per profile from the last 24 hours,
including uploads, moves, folder syncs, deletions, pins and downloads.
Repeated saves to the same path refresh one upload entry with the latest
size and time, moving it to the top of history.
Shared downloads use a verified shortcut path. When several shortcuts point
to the same folder, the displayed name can differ from the one you opened.
Read-ahead can complete a download even for a small preview. Shared downloads
track coverage separately for each open handle. The checkmark records a
completed transfer and does not guarantee offline availability.
History is best effort: a file read in more than 4,096 disjoint ranges
or a burst of completions while the journal is busy can leave entries out.
Times are local. Hover over a timestamp for the full date and time zone.
The history survives restart and includes changes made while the window was
closed. Older entries may lack timestamps or sizes. Cache hits alone do
not create entries. Remote changes from other devices are excluded.
Cancelled deletions appear in **All activity** with recovery advice for up to a day.
File names stay out of tray menus and
desktop notifications. Use `pilvora status --watch` for the full queue.

Plasma and Ubuntu's AppIndicators support StatusNotifierItem. On stock
GNOME, enable [AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/)
if you want the panel icon.

## General settings

Use the gear in **Manage profiles** or choose **Settings** in the tray.

Under **General**, **Start tray icon at login** is on by default. The first
time you run Pilvora, it creates a per-user XDG autostart entry
for the current executable. At desktop login the tray starts silently,
even if the panel is still loading. Changes take effect at the next login
and apply to all profiles. Each profile's mount service remains independent.

**Install video optimisation rules** is off by default. It helps Files
identify [camera sidecars](../docs/nautilus.md#video-optimisation-rules)
by name without reading their contents. The rules apply across your
desktop. Untick the box to remove them.

Find your saved profile and choose **Configure profile**. Switch directly between
**Account**, **Folders**, and **Storage and startup**. Choose **Review changes**.
A stopped profile stays stopped unless you select **Mount now**.

For a mounted profile, **Apply changes…** asks before restarting the service
or remounting the folder. Close open files first. **Cancel** returns to review.
If you only changed cache, thumbnails, search indexing or
[Trash behavior](../docs/filesystem.md#skip-gnome-trash), **Save for next mount**
saves without interrupting access or signing in. A manual remount uses saved
profile settings, so one-time command-line overrides no longer apply.

**Defaults for new profiles** sets the public Microsoft application ID, cache
limit, remembered sign-in and **Skip Trash in GNOME Files** (`no_trash`) for
future profiles. **Add profile** opens the setup wizard.

Leave the application ID blank for automatic detection. The wizard checks
`PILVORA_CLIENT_ID`, then `client_id` in the selected default profile.
If neither is available, it reuses an ID only when the named profiles
with valid IDs agree. Otherwise it uses the built-in Pilvora
registration. No sign-in, tenant or file permissions are copied
from other profiles. Override the ID for a new profile under **Advanced
settings**, for example when a work account requires a different registration.

The desktop saves explicit preferences to `~/.config/pilvora/gui.toml`
(or `$XDG_CONFIG_HOME/pilvora/gui.toml`). The detected ID stays in
the original configuration until you finish creating a profile.

## Set up a profile

Choose **Add profile** in the menu or **Manage profiles**. Both binaries
must be from the same build. The wizard runs entirely on the desktop and
uses your default web browser for Microsoft sign-in.

1. Choose OneDrive Personal, OneDrive for
   Business, SharePoint Online or [Shared folder link](../docs/sharing.md#mount-a-folder-from-a-link).
   Shared folder links default to **Read only**. Choose **Read and write · immediate uploads** to edit the owner’s files online. Paste the sharing link and
   review the resolved folder before saving. For SharePoint Online, enter the **site** URL,
   for example `https://contoso.sharepoint.com/sites/Design`. Check the
   [SharePoint permissions](../docs/setup.md#sharepoint-online) for site discovery.
2. Check the suggested folder is empty and outside other sync folders.
   Choose file access, whether to remember sign-in and whether to mount at
   login. New writable profiles default to **Read and write · background uploads**.
   Choose **Read only** to prevent changes. The wizard suggests a unique profile
   name and a folder for each account.
3. Choose **Sign in with Microsoft**. New profiles using the built-in
   registration open your system browser. Return to the setup window, review the
   profile and choose **Finish**, then **Open folder**.

### Advanced settings

Expand **Advanced settings** before signing in to change the profile name,
use a device code, enable shared folders or choose extra steps after sign-in.

- To override the suggested registration, enter a public
   [Application (client) ID](../docs/setup.md#register-a-microsoft-application)
   and, if needed, a specific Microsoft tenant. The app registration must
   allow public client flows. Never enter a password or client secret here.
- Select **Enable shared folder shortcuts** before signing in to
   [browse or edit shared folders](../docs/sharing.md). Writable access
   requests `Files.ReadWrite.All`. Saves in shared folders wait for Microsoft.
- Clear **Sign in with browser instead of a device code** to use a device code.
   Custom registrations need a [localhost redirect](../docs/setup.md#optional-browser-sign-in)
   for browser sign-in. With a device code, enter the short code on the Microsoft
   page the wizard opens. If the browser shows a [redirect error](../docs/diagnostics.md#microsoft-sign-in-errors)
   for a personal account, check the **www.microsoft.com/link** option.
   The wizard continues automatically after sign-in.
   Choose a document library if prompted. An existing profile can reuse its
   saved sign-in. To replace an expired sign-in, select **Sign in again**
   under **Sign-in options**.
- Select **Choose folders, offline downloads and cache settings** for more
   steps after sign-in. SharePoint always includes these steps. Browse the
   remote folders or enter a path such as `/Documents`. Keep `/` to mount
   the entire drive or library.
- Set the cache limit and mount options, review your choices and select
   **Finish**. **Download the selected folder for offline use** recursively
   pins its current contents, which can exceed the cache limit. Leave it
   unchecked to fetch files on demand. Existing pins are preserved. Choose
   **Continue in background** during an offline download to close the wizard.
   If you selected **Mount now**, the mount starts when the download finishes.

**Configure profile → Account → Sign-in options** shows the profile’s application
ID and tenant. Changing either starts a fresh sign-in for the same drive.
If you keep **Remember sign-in** selected, saving replaces the saved
sign-in for the selected access mode. Cancelling before saving preserves
the old sign-in. Use **Add profile** for another account or library.

Use **Back** during sign-in to retry without losing your choices. If consent
is blocked, ask your administrator to approve the application. If the
keyring is unavailable, unlock it or clear **Remember sign-in**.
If saving sign-in fails after the cache is created, use **Recover profile**
on that entry in **Manage profiles** with the same drive and folder. This recovery
path keeps the full setup steps so you can check the previous folder.

Under **Configure profile → Storage and startup → Local-only directories**,
use **Add directory name** for each custom name. Edit a name in place or
use its delete icon to remove it. **Choose…** selects a trusted local
Git ignore file and **Clear** removes the selection. **Developer compatibility**
adds `.git`, `node_modules`, `.venv`, `__pycache__` and `target`. It starts
off and leaves custom names and the ignore file intact when turned off.

After remounting, only newly created matching directories stay local.
Existing synced directories keep syncing. Existing local-only directories
stay local and have **no cloud backup**. See
[local-only directories](../docs/cache.md#local-only-directories).

For writable profiles, **Storage and startup** also offers
[Skip Trash in GNOME Files](../docs/filesystem.md#skip-gnome-trash).
An existing Trash folder takes precedence. Deleting local-only files
or new files awaiting their first upload is permanent when Trash is skipped.

**Mount now** works without a saved login. **Mount automatically when I log
in** requires a remembered sign-in in the Secret Service keyring and installs
a systemd user service. Clear **Mount now** to save the profile for later.
Clearing **Remember sign-in** skips the keyring. To delete existing saved
credentials, unmount and run `pilvora --profile NAME logout`.
Cancelling before Finish leaves the profile unchanged. To edit a profile,
choose **Configure profile**. Browsing remote folders or applying account
and folder changes checks the saved sign-in for the selected access mode.
Switching from write-back to [shared folders](../docs/sharing.md) may
require a separate read-only sign-in. The client checks the drive before
listing remote folders. For an existing personal drive with tenant
`common`, it directs fresh sign-ins to Microsoft's personal account picker
and keeps `common` for the saved sign-in.

## Menu and status

- The cloud shows a gray dash for stopped, a green check for mounted, a blue
  arrow during transfers, amber for offline or unsynced items, and a red
  warning for conflicts, interrupted edits or unreadable status. A green
  check describes the local mount; it does not certify cloud availability.
- **Sign-in required** and **Check keyring** show a red warning. **Sign-in
  refresh delayed** shows amber for a temporary problem. Click the desktop
  notification to open **Manage profiles** and see [recovery steps](../docs/diagnostics.md#authentication-warnings)
  for the affected profile. You get one notification while the same warning
  persists, including during repeated login service attempts. The tray
  withdraws it when the warning clears. Opening **Manage profiles** leaves mounts running.
- **Open folder** opens a mounted directory in the default file manager.
- **View online** opens the profile’s last connected folder or library in
  your default browser, even when stopped. If the client hasn’t saved a
  Microsoft web address yet, it opens OneDrive or SharePoint instead.
  Your browser may ask you to sign in or switch accounts. With just one
  cloud profile, **View online** is also on the main tray menu.
- The profile menu offers start, stop and restart for installed user services.
  **Start service** shows **Starting service…** in the tray and a spinner
  in **Manage profiles** until the mount is ready. If the mount hasn’t appeared after
  30 seconds, **Manage profiles** reports the delay and the service can keep trying.
  For a stopped profile with a saved mountpoint and keyring sign-in, **Install
  login service** offers to start it now and at login. Choose **Stop service**
  followed by **Disable startup** to remove the service and keep the profile,
  saved sign-in and cache.
- If **Stop service** or **Restart service** takes a moment, a window lists
  [processes holding the mount open](../docs/diagnostics.md#slow-or-disconnected-unmounts).
  Close the indicated files or tabs, or run `cd ~` in the listed terminal.
  **Hide** leaves the request running. Select **Show processes** to reopen
  the list.
- Profiles without a service have **Mount** and **Unmount** controls. Close
  files before unmounting. The tray never stops a mount when it exits.
- When new conflicts appear, click the desktop notification or open
  **Sync status** on the profile. Conflicts stay above the scrolling
  **All activity** list. Choose **Resolve…** beside a file or **Review all…**
  to compare multiple files. On a running online write-back mount,
  choose **Keep both**, **Overwrite online** to upload your version, or
  **Overwrite local** to discard your local edit and download the OneDrive
  version. **Apply to all** covers the remaining
  files in that review. **Close review** leaves unresolved edits saved
  locally and unsynced. See [conflict recovery](../docs/recovery.md#review-file-conflicts)
  for manual recovery and terminal commands.

Use **Set as default** to choose which profile terminal commands use when
you omit `--profile`. A profile with **Missing settings** can be
[recovered or archived](../docs/profiles.md#recover-or-archive-missing-settings).

The app discovers named profiles using the CLI's configuration
and state directories. While download progress is enabled or Sync status
is open, it requests live transfer
names and byte counts from the mount's private `transfers.sock`. It reads
`activity.sock` for aggregate counters and counts unsynced edits in
the SQLite journal with a read-only connection. Counts include files, moves
and folders across the whole profile. The app sends conflict choices to the
mount over its private `conflicts.sock`. Byte totals cover the current mount
session. The monitor checks every three seconds with a live profile and
every ten seconds otherwise; opening the menu or selecting **Refresh**
requests a fresh check.

For mounts with [adaptive polling](../docs/cache.md#directory-refresh), **Manage profiles**
shows the last successful delta check in local time and the current interval.
While a check is running or waiting to retry, the same line shows that status.
A successful check can find zero changes. Viewing **Manage profiles** does not trigger a
delta check or keep the mount on its faster schedule.

An ad hoc mount with a custom `--state` directory is still listed under
**Open folder**. For its activity counters, launch the tray with the same
`PILVORA_STATE` base directory or save `state` in the profile.
User services use their saved settings regardless of that environment variable.

## Update from the checkout

Run `./update.sh` from the repository root to update the selected
[mount service](../docs/profiles.md#upgrade-an-installed-service), tray and
existing user Nautilus and GNOME Shell extensions. Use `./update.sh --desktop-only`
to build the tray and install or refresh both extensions without touching
any mounts. `./update.sh --tray-only` skips both extensions.

The updater builds the tray and CLI in the checkout. It also replaces existing
tray binaries and their adjacent CLI in `~/.local/bin` and Cargo's install
directory under your home. It skips symbolic links and wrapper scripts.
A running tray from one of these locations restarts through the desktop
session bus. A stopped tray stays stopped. Automatic restart uses
`/usr/bin/python3` with GTK 4 bindings (`python3-gi` and `gir1.2-gtk-4.0`
on Debian and Ubuntu). Finish setup, conflict review and service changes
first. If the tray cannot restart, choose **Quit tray** and
reopen it. Files stays open until you [reload the extension](../docs/nautilus.md#enable-the-extension).

## Optional desktop launcher

If you installed the launcher manually, `update.sh` leaves it unchanged.
Retire the old `io.github.ocdi.OneDriveFuse.desktop` entry and install the
new launcher and icon below. Reapply any customisations to the new entry.

Put both binaries in the same directory on your desktop session's `PATH`:

```sh
cargo install --locked --path .
cargo install --locked --path gui
install -Dm644 gui/pilvora.svg \
  "${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps/io.github.ocdi.Pilvora.svg"
install -Dm644 gui/io.github.ocdi.Pilvora.desktop \
  "${XDG_DATA_HOME:-$HOME/.local/share}/applications/io.github.ocdi.Pilvora.desktop"
```

The **Pilvora** launcher opens **Manage profiles**. Installing it does not enable
autostart or install any mount services.

## Tests

```sh
cargo test --locked --manifest-path gui/Cargo.toml
```

The default tests use temporary profiles, SQLite journals and local sockets.
To include the GTK form test, use `-- --include-ignored --test-threads=1`
on a desktop or under `xvfb-run -a`. No Microsoft account is needed.
