# Profiles and login services

`pilvora setup` saves the client ID, tenant, remote folder, local
mountpoint and access mode. The CLI, [desktop app](../gui/README.md) and
systemd user service use the same profile. If no application ID is supplied,
the client uses the [built-in Pilvora registration](setup.md).

## Find your profile

| | Profile named `default` | Profile named `work` |
| --- | --- | --- |
| Command | `pilvora --profile default status` | `pilvora --profile work status` |
| Configuration under `~/.config/pilvora/` | `profiles/default.toml` | `profiles/work.toml` |
| State under `~/.local/state/pilvora/` | `profiles/default/` | `profiles/work/` |
| User service | `pilvora@default.service` | `pilvora@work.service` |

On a fresh installation, `pilvora setup` creates a profile named `default`.
Use `pilvora --profile personal setup` to choose another name. The first
saved profile becomes the default. Change it with **Manage profiles → Set
as default** or `pilvora --profile work set-default`. Now `pilvora status`
uses `work`. Existing mounts and login services stay with their original profiles.

The selection lives in `~/.config/pilvora/default-profile`. A single saved
profile needs no selection file. If several profiles remain after removal
or import and none is selected, specify a name or choose a new default.
Use explicit names in scripts that should always use the same account.

Use a different profile and empty mount directory per account or library.
Names accept 1–64 ASCII letters, digits, hyphens or underscores.

An absolute `XDG_CONFIG_HOME` replaces `~/.config`, including for the
`systemd/user` unit directory. `state` sets the base for cached files and
the upload journal. All profiles append `profiles/<name>/` to that base.
Keep the state private and outside other sync trees. It includes
[unencrypted data](cache.md#disk-space-and-eviction).

## Recover or archive missing settings

A journal without a matching settings file appears as **Missing settings**.
Use **Recover profile…** with the original account, library and remote folder.
Restore local-only rules before enabling writes. If you still have the original
settings file, restore it under the same name while the profile is stopped.

To take a stopped profile off the list while keeping all its files, disable
startup and choose **Archive local data…** or run
`pilvora --profile personal archive-profile --confirm`. This renames
`profiles/personal` to `profiles/.archived-personal` under the state base.
It preserves pending edits, cached files and keyring entries. It frees no
disk space. The archive reserves that name to protect the saved sign-in.
To undo it, quit the tray and rename the directory back. Never merge directories or overwrite an existing profile.

## Remove a profile

In **Manage profiles**, check **Sync status** and finish any pending work.
Unmount the profile, or choose **Stop service** followed by **Disable startup…**.
Choose **Remove profile…** and confirm. For a stopped named profile, the
equivalent terminal command is `pilvora --profile work remove-profile --confirm`.

Removal locks the saved profile and checks its entire local journal, including
changes outside the selected folder. It does not contact OneDrive. A missing
or unreadable journal, unfinished setup, pending changes, conflicts, incomplete
offline downloads, shared recovery copies or local-only directories block
removal. Two saved profiles sharing a state directory also block removal.
Cancelled delete notices expire after 24 hours. Move local-only data
elsewhere and remove the empty local-only directories through the mount first.
If an interrupted deletion left entries invisible in the mount, unmount and
move the remaining entries from the profile’s `local-only` directory to a
safe location. For shared edits, verify the recovered copy and move its
entire `edit-…` folder, including `info.json`, out of `shared-edits`.

Removal clears saved sign-in, settings, the journal and indexed cached copies,
including offline downloads. Cloud files, the mount folder and unrelated files
stay in place. The desktop keyring must be accessible for cloud profiles.
Removal also checks for untracked files in the cache. If it finds any it
cannot identify, review them and move them elsewhere before retrying.
If cleanup is interrupted, retry the terminal command. Once removal starts
clearing the account identity, the profile stays unavailable until you
finish removing it.

## Profile settings

Choose **Configure profile…** in Settings or the tray menu, then **Review changes**.
If the profile is mounted, **Apply changes…** asks before restarting the service
or remounting. When only cache, thumbnail, search indexing or Trash preferences
changed, **Save for next mount** lets you keep working without signing in again.
Account and folder changes require verification. If verification or mounting
fails after shutdown, check **Manage profiles** before starting the profile again.

Setup writes a private TOML file (mode `0600`). Here is a OneDrive
example with remembered sign-in:

```toml
client_id = "YOUR-APPLICATION-CLIENT-ID"
tenant = "common"
folder = "/"
mountpoint = "~/OneDriveMount"
remember = true
mode = "write-back"
cache_free_percent = 10
indexing = "exclude-all"
ttl = 15
delta_interval = 30
verbose = false
# log_file = "~/pilvora.log"
```

Use absolute local paths or `~/...`. Keep passwords, client secrets and
tokens out of this file. Changes apply on the next mount or
`pilvora service restart`. Stop the mount before running `setup`
again; it rewrites the file after confirmation.

- `folder` selects the remote root. [Change it online](cache.md#changing-the-mounted-folder)
  only after resolving pending edits. SharePoint profiles also save `drive_id`.
- `mode` accepts `read-only`, `write` and `write-back`. Setup selects `write-back`
  for new profiles. A config without `mode` stays read-only. For a single mount,
  override it with `mount --read-only`, `mount --write` or
  `mount --write --write-back`. See [save behavior](filesystem.md).
- `no_trash = true` asks [GNOME Files to skip Trash](filesystem.md#skip-gnome-trash)
  on writable mounts. The default is `false`. An existing Trash directory
  takes precedence. Upgrade older service executables before adding this key.
- Writable OneDrive Personal mounts can recycle a folder that OneDrive
  reports as empty without a usable content tag. Files added after the
  final check may go to the OneDrive Recycle Bin with the folder.
  Set `recycle_empty_folders_without_ctag = false` to require a content tag.
  Use `mount --recycle-empty-folders-without-ctag` to override that setting
  for one mount. Remove the profile key before downgrading to a version
  that does not support it.
- `indexing` controls [background search indexing](#background-search-indexing).
  Setup defaults to `"exclude-all"` for new profiles. Existing profiles
  without the key keep their desktop settings.
- `shared_folders = true` enables experimental [shared folder shortcuts](sharing.md)
  on online mounts. OneDrive requests delegated `Files.Read.All` for reading
  or `Files.ReadWrite.All` for editing. Shared saves always wait for Microsoft.
  The default is `false`.
- `video_downloads = "balanced"` sets the [video read policy](cache.md#how-reads-use-the-cache).
  Balanced uses ranges for recognized thumbnailers and full downloads for
  players. Use `"conservative"` for ranges or `"aggressive"` for full
  downloads across all readers. Override it for one session with
  `mount --video-downloads conservative`. Older clients reject this key;
  remove it before downgrading. Omitting it selects Balanced.
- `cloud_thumbnails = true` enables experimental [OneDrive thumbnails](nautilus.md#experimental-onedrive-thumbnails)
  for online mounts. The default is `false`. Upgrade the service before
  adding this key, or try `mount --cloud-thumbnails` for one session.
- `thumbnail_limit = 10000` sets the maximum pending links per mount
  (1–65,535). `--thumbnail-limit` overrides this
  for one mount. Neither limit enables cloud thumbnails on its own.
  Before downgrading to a version without thumbnail support, stop the
  mount and remove **both** `cloud_thumbnails` and `thumbnail_limit`
  from the profile, or restore a compatible profile backup. Older CLI,
  setup and login service executables reject either key, even when
  `cloud_thumbnails = false`. Leave the state and queued edits intact.
- `cache_free_percent` sets the local free-space target (1–99). Remove it
  to use `cache_mib` as a fixed limit instead. Existing fixed limits are
  preserved. Upgrade the client and service before adding the new key.
  See [local disk space](cache.md#local-disk-space).
- `ttl` and `delta_interval` control [refresh](cache.md#directory-refresh).
  `delta_interval` sets the base for [change checks](cache.md#directory-refresh).
  The default of 30 seconds gives 15-minute reconciliation while WebSocket
  notifications are connected. `polling_only = true` disables notifications
  and uses adaptive polling (5 seconds during use and 5 minutes when idle).
- `local_only`, `developer_compatibility` and `ignore_file` set
  [local-only directory rules](cache.md#local-only-directories).
- `verbose` and `log_file` enable [diagnostics](diagnostics.md#collect-a-private-log)
  for mounts and `sync`.

For foreground commands, explicit flags take precedence over
`PILVORA_CLIENT_ID`, `PILVORA_TENANT` and `PILVORA_STATE`, which
override saved settings. An explicit `--local` test mount ignores profile
TOML. The systemd unit clears those three environment overrides and runs
`mount --non-interactive` using the saved profile.

## Background search indexing

Search indexers can read documents to extract text even when you haven't
opened them. This can cause **Partial read** entries in **Sync status → All activity**. To reduce
these reads, choose **Configure profile…**, then go to **Storage and startup** and set
**Background search indexing**. Apply now or save for the next mount. Upgrade older
service executables before adding `indexing` to a profile.

| Choice | Profile value | One-session mount flag |
| --- | --- | --- |
| Exclude entire drive | `"exclude-all"` | `--prevent-indexing` |
| Exclude selected folders | `"selected"` | `--index-selected` |
| Allow indexing everywhere | `"allow"` | `--allow-indexing` |

In **Exclude selected folders** mode, right-click one ordinary folder in
GNOME Files or Dolphin and choose **OneDrive → Exclude from search indexing**.
Use **Remove search exclusion** on the same folder to undo it. Children
inherit the exclusion. Removing a parent rule preserves any separate child
rules. These actions require cached directory listings (`ttl` above zero).

Rules are independent of pins. They stay in the profile's local state when
you switch modes. They apply to paths within the configured remote root:
after moving or renaming a folder, exclude its new path separately. A new
folder created at the old path inherits that path's rule.

- **GNOME:** When LocalSearch checks for `.trackerignore` in an excluded folder,
  it sees an empty read-only file. The virtual marker stays out of directory
  listings and OneDrive. A real entry with that name takes precedence.
  LocalSearch ignores markers on explicitly configured search roots. Check
  `localsearch index` and remove any explicit inclusion of the mount or
  its subfolders in GNOME Search Locations if necessary.
- **KDE:** Install the [Dolphin integration](dolphin.md#install-from-source)
  and ensure `pilvora-baloo` is on the mount process's `PATH`. The
  helper uses KDE's configuration library to add paths to Baloo's excluded
  folders without removing existing rules. Explicit inclusions take precedence.
  The helper sets `baloofilerc` to owner-only access when writing folder paths.
  Temporary entries end in `/./`. Baloo treats this spelling like `/`.
  The helper records a hash for each temporary entry in the same file so
  it can distinguish its rules from your own after a crash. Entries without
  that ownership record are left alone, even if they end in `/./`.
  If Baloo cannot confirm a reload, the mount logs a warning. Selected-folder
  mode retries automatically; for a whole-drive exclusion, remount after
  restoring the desktop session bus.
  If the home path contains a comma or backslash, a path contains a dollar
  sign, or the exclusion list is inherited or uses
  variables other than `$HOME/`, the helper can skip the update to avoid
  rewriting those settings. Use KDE File Search settings in that case.
  Whole-drive and saved folder exclusions run before mounting to cover the first scan. A
  stalled helper can delay startup by about four seconds. If KDE settings
  are busy, check **System Settings → File Search** and retry by remounting.
  Each managed folder needs an open file descriptor to coordinate overlapping
  mounts. If the helper reaches its limit, it keeps the last successful
  selection. Prefer a parent exclusion for large collections of folders.
  Normal shutdown removes exclusions added by the mount. After a crash,
  the next session that excludes the same path takes over its temporary
  entry and removes it on shutdown. **Allow indexing everywhere** skips
  the helper, so check File Search for leftover exclusions if you switch
  to that mode after a crash. Adding a custom variable to the list while
  mounted can prevent cleanup even on a normal unmount.

Changes take effect when the indexer next checks a folder. Allowing
indexing leaves your own desktop exclusions intact. These settings don't
clear existing search results, block file previews or prevent reads by
other applications.

## Remembered sign-in

`remember = true` or `--remember` stores the refresh token with its
application ID and authority in Linux Secret Service, such as GNOME
Keyring. Access tokens stay in memory. Read-only and writable sign-ins
use separate entries for each state directory. A saved sign-in is only
reused for the same application ID and tenant. Follow the
[registration change steps](setup.md#change-the-registration-for-an-existing-profile)
to switch either value.
`--no-remember` skips the keyring for a single command.

A locked or unavailable keyring can cause an error. There is no plaintext
fallback. Applications with access to your unlocked keyring may access
saved credentials. To remove both sign-ins and saved upload session URLs,
unmount first, then run `pilvora logout`. The cache, pending edits,
configuration and Microsoft consent remain. Log out before moving a state
directory because its absolute path identifies the keyring entries.

## Start at login

Choose remembered sign-in and login startup during setup, or stop the
foreground mount and run the following as your regular desktop user:

```sh
pilvora service install
pilvora service status
pilvora status --details
```

The installer checks the sign-in in your terminal, enables startup and
starts the mount immediately. It needs a systemd user session and an
unlocked Secret Service keyring. It does not require `sudo`.

| Command | Effect |
| --- | --- |
| `pilvora service stop` | Unmount until you start it or log in again. |
| `pilvora service start` | Start the installed service. |
| `pilvora service restart` | Remount with updated settings. |
| `pilvora service update` | Replace the installed client and restart the service if running. Keep the login startup setting. |
| `pilvora service uninstall` | Stop and disable startup. Remove only the generated unit and executable, keeping settings, credentials, cache and pending edits. |

## Upgrade an installed service

If you used an unnamed Pilvora v0.8 profile, follow the
[v0.8 upgrade steps](release-notes.md#upgrading-from-pilvora-v080)
before replacing the package. Uninstall the old `pilvora.service` with v0.8
and reinstall the service under the profile's new name after migration.
For OneDrive Fuse installations, use the
[separate migration steps](release-notes.md#moving-from-onedrive-fuse).

Services installed with `/usr/bin/pilvora` link to that executable
under `~/.local/lib/pilvora/`. Each package upgrade takes effect on
the next service start. Running mounts stay on the previous version until
restarted. Removing the package prevents linked services from starting.

The Pilvora package’s tray offers **Update service…**
for a managed profile with a private copy or an older running executable.
Reopen the tray after upgrading. Confirm the update to switch that profile
to the system package, including if you previously installed a custom build.

To migrate a service from the terminal, run
`/usr/bin/pilvora service update` once with a package that supports
linking. Repeat for each named profile with
`/usr/bin/pilvora --profile NAME service update`. You can also use
these commands to apply an upgrade immediately after closing open files.

Source builds and unpacked archives install a private copy per profile.
Updating a service from a source build switches it back to a private copy.

Close files and tabs on the mount and leave its directories in all shells.
From a source checkout, run one of these commands as your regular user:

```sh
./update.sh                  # default service and existing desktop components
./update.sh --profile work   # work service and the same desktop components
./update.sh --release        # optimized builds
./update.sh --service-only   # skip the tray and extensions
./update.sh --desktop-only   # update the tray, Nautilus and GNOME Shell extensions
./update.sh --tray-only      # update the tray and its CLI, no remount
./update.sh --nautilus-only  # install or refresh the Nautilus extension
./update.sh --gnome-only     # install or refresh GNOME download placement
```

The script builds the selected components before updating the service.
It detects an existing [tray](../gui/README.md#update-from-the-checkout)
and a user-installed [Nautilus extension](nautilus.md#enable-the-extension).
Both use the same GTK build. A running tray restarts when safe. A stopped
tray stays stopped. Files stays open: after transfers finish, run
`nautilus -q` and reopen Files to load the extension. Desktop updates apply
to all profiles. Use `--profile work --service-only` for just one service.
The updater also refreshes existing user copies of the optional
[GNOME Shell extension](../gui/README.md#position-the-download-window-on-gnome).

The script leaves Git and system packages alone.

Both methods update an **existing** service. If the mount is running, the
client checks for open files and working directories. If it reports a
process, leave the folder or close the file and retry. The client installs
the new link or copy before requesting a normal restart and checks for the mount
for up to 30 seconds after restart. A stopped service stays stopped. The
login startup setting, profile, keyring and cache are preserved.
If the client cannot verify that the configured mount belongs to the service
(for example, its desktop actions socket is unavailable), check the mountpoint
and stop the service before updating. Start it again after the update.

With older packages that lack `service update`, use `service stop` then
`service install` with the new executable. This enables and starts the service.

## Refresh a sign-in

The service retries startup failures every 30 seconds and never prompts
for interactive sign-in. If the saved sign-in expires or you change access
mode, stop the service and run `pilvora service install` in a
terminal to complete any sign-in prompt. If you need to forget the old
credentials, run `pilvora logout` while stopped before reinstalling.
See [startup diagnostics](diagnostics.md#check-login-startup) for the journal.

[Back to the README](../README.md)
