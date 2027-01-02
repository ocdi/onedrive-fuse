# Pilvora v0.9.0 (beta)

Pilvora can mount a shared folder from a link, show sync activity across
profiles and reduce waits when editors and Git save or rename files.

## What’s new

- **Mount shared folders from links.** Paste a Microsoft folder link into a
  [new shared profile](sharing.md#mount-a-folder-from-a-link). It opens
  read-only by default. Choose immediate uploads if you need to edit and your
  account has write access. Shared-link profiles require an online connection.
- **Manage profiles and activity together.** Choose a
  [default from your named profiles](profiles.md#find-your-profile) and use
  Sync status to see activity across mounts, including move details.
- **Keep build and dependency folders local.** Set up
  [local-only directories](cache.md#local-only-directories) in the profile
  editor. The rules apply when creating new directories. Existing synced
  directories keep syncing.
- **Save and rename with fewer waits.** Write-back can coalesce updates while
  an upload is running, and pending folder edits survive renames and listing
  refreshes. Completed ONLYOFFICE XLSX and PPTX saves can queue for upload
  while the editor stays open. [Tested application workflows](compatibility.md)
- **Recycle empty OneDrive Personal folders.** If Graph omits the content tag,
  Pilvora retries by folder ID and uses the folder’s eTag by default after
  confirming it is empty. A file added after the final check may go to the
  OneDrive Recycle Bin with the folder. Set
  `recycle_empty_folders_without_ctag = false` to require a content tag.
  [Folder removal behavior](filesystem.md#remove-files-and-folders)

## Upgrading from Pilvora v0.8.0

Close open files and finish transfers before upgrading. If you used an unnamed
profile, quit the tray, stop mounts, uninstall its login service if installed
and sign out of any remembered login while v0.8.0 is still installed. Back up
settings and state. Install the new package, then
[migrate the unnamed profile](#migrate-an-unnamed-profile) before mounting again.

If all your profiles already had names, install the matching package, restart
the tray and [update or restart each mount service](profiles.md#upgrade-an-installed-service).
For GNOME Files, run `nautilus -q` to close its windows, then reopen Files to
load the extension.

## Beta verification

Manual connection checks passed for OneDrive for Business and a SharePoint
document library. End-to-end transfers with pre-authentication disabled,
delta propagation and recovery on live tenants are pending.
The new ONLYOFFICE XLSX and PPTX save detection has been tested on local
mounts. [Tenant verification](https://github.com/ocdi/pilvora/issues/10) ·
[Application compatibility](compatibility.md)

## Moving from OneDrive Fuse

Pilvora uses new package and command names. Follow the steps below to move your
state and restore your settings before starting the new client. For a fresh
installation, follow the [setup guide](setup.md).

1. With the old client, close open files and wait for transfers to finish.
   Run `onedrive-fuse status --details` for every profile. Add
   `--profile work` immediately after the command for a named profile.
   Resolve conflicts and [recover unsynced work with the old client](https://github.com/ocdi/pilvora/blob/v0.7.0/docs/recovery.md)
   before continuing.
   If you cannot finish an upload, keep the old installation and state intact.
2. In the old tray’s **Settings → General**, untick **Install video optimisation rules**
   to remove any desktop-wide rules and disable **Start tray icon at login**.
   Quit the tray. For each installed login service,
   run `onedrive-fuse service uninstall` with the appropriate profile.
   Unmount any manual mounts. Verify that all mounts are stopped. If you
   remembered a login, run `onedrive-fuse logout` for that profile to clear
   its old keyring entries. **Do not run remove-profile**. It deletes state.
3. Back up your configuration and the entire private state directory,
   including the SQLite journal, pending files and offline content.
   For the default state location, run the following as your normal user.
   If both directories exist, stop and inspect them. Never merge them.

```sh
mv -T --no-clobber -- "$HOME/.local/state/onedrive-fuse" "$HOME/.local/state/pilvora"
```

Check that the old path is gone and the new directory contains your data.
If you used a custom state base, keep it in place and pass `--state BASE`
to both migration and setup. Existing named profiles keep `profiles/<name>`.
If you had an unnamed profile, migrate its journal after installing Pilvora
and before running setup.

## Set up Pilvora

Remove the old package and install the matching Pilvora package. Remove
old manually installed launchers, autostart entries and file manager plugins
before installing their replacements. The new desktop ID is
`io.github.ocdi.Pilvora`. The optional GNOME Shell extension is
`pilvora-download@ocdi.github.io`. Sign out and back in to reload extensions.

### Migrate an unnamed profile

Skip this section if you only used named profiles. If you have an earlier
Pilvora build with a root `config.toml`, first use that build to finish sync,
uninstall the old `pilvora.service` with `pilvora service uninstall` if you
installed it, unmount, log out and quit the tray.
Back up both the configuration and state directories. A saved sign-in is
tied to its old state path.

With the new CLI, choose an unused name. If `default` already exists,
use another name such as `personal` throughout.

```sh
pilvora --profile default migrate-profile --confirm
```

The command moves the root journal, SQLite sidecars, cache and local-only
data together. Other named profiles stay in place. It refuses an occupied
destination or a busy journal. If settings publication was interrupted, rerun
the same migration command with the original name. Keep the backup
and any `.migrating` directory. Inspect both locations before continuing.
Never combine journals or start the old client against a partial migration.

An existing Pilvora `config.toml` moves to `profiles/default.toml` and the
migrated profile becomes the default. If the profile had Pilvora settings,
check the saved access mode and exclusions before mounting. Run
`pilvora --profile default mount` to sign in and mount manually, or use
`pilvora --profile default service install` to sign in, restore login startup
and start the mount. Substitute the name you chose for `default`.

For OneDrive Fuse state without a Pilvora configuration, continue with setup
using the chosen name. If you kept a custom state base without a Pilvora
configuration, include `--state BASE` on both commands.

### Restore account settings

**During setup, answer no** if asked to install a systemd user service to
mount now and at login. This starts the mount immediately if accepted.
Wait until you have restored and checked your local-only rules before
running the suggested mount command or installing the service.

Use the original Microsoft account, drive, remote folder and mount location.
Replace `work` with the actual profile name in every command.

- **OneDrive** — run `pilvora --profile work setup`.
- **SharePoint** — run `pilvora --profile work setup --drive-id DRIVE_ID` using the old profile’s `drive_id`, or use `pilvora --profile work setup --sharepoint SITE_URL` and select the same document library.

Sign in again when prompted. Pilvora does not import OneDrive Fuse settings
or keyring entries. Use your backup as a reference for access mode, indexing
and offline settings.

**Before starting a writable mount or installing a login service**, restore
any `local_only` and `ignore_file` settings from the old configuration in
the [new profile](profiles.md#find-your-profile). Without these rules, newly
created directories that used to be excluded can upload to OneDrive.
Run `pilvora --profile work preview /app/target/ /app/private/` with your
own directory paths. Check that every excluded directory reports `local-only`.
See [local-only directories](cache.md#local-only-directories) for details.

Check the same profile with `pilvora --profile work status --details`.
If you want it to mount now and at login, run `pilvora --profile work service install`
after verifying the exclusions. Repeat for each profile.

Update scripts to use `pilvora` and `pilvora-tray`. The new settings directory
is `~/.config/pilvora` or `$XDG_CONFIG_HOME/pilvora`. Replace
`ONEDRIVE_FUSE_STATE`, `ONEDRIVE_CLIENT_ID` and `ONEDRIVE_TENANT` with
`PILVORA_STATE`, `PILVORA_CLIENT_ID` and `PILVORA_TENANT` respectively.
See [profiles and services](profiles.md) for unit names and path overrides.
