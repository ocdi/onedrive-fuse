# Pilvora v0.8.0 (beta)

The package, command and Linux desktop app now share the name Pilvora.
This is a breaking change for OneDrive Fuse installations. New installations
can start with [setup](setup.md). Existing users should finish the steps
below **before mounting with Pilvora**. There is no automatic migration.

## What’s new

- **Resume interrupted uploads.** After a crash, remount online with
  write-back and remembered sign-in enabled. Pilvora can continue a large
  upload from the point OneDrive confirms if the saved session still matches
  the file and destination. If it cannot verify the next step, Pilvora keeps
  the local copy for [recovery](recovery.md).
- **Avoid repeat downloads.** When only a file’s metadata changes, Pilvora
  can verify and reuse a complete cached copy instead of downloading it
  again. This works even for large videos and leaves unsynced edits alone.
- **Remove a stopped profile.** In **Manage profiles**, choose **Remove
  profile…** to clear local settings, saved sign-in and cached copies,
  including offline downloads. Pilvora blocks removal if it finds pending
  changes, conflicts or local-only directories. Cloud files and the mount
  folder stay in place. [Review the removal checks](profiles.md#remove-a-profile)
  before using this option. Skip it when migrating.
- **Choose your default profile.** All profiles have names. Change the
  [default selection](profiles.md#find-your-profile) without restarting any
  mount. If the settings file is missing, you can recover or archive its data.

## Moving from OneDrive Fuse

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
uninstall the old `pilvora.service`, unmount, log out and quit the tray.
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
migrated profile becomes the default. Check the saved rules and sign in
again. For OneDrive Fuse state without a Pilvora configuration, continue
with setup using the chosen name. If you kept a custom state base without
a Pilvora configuration, include `--state BASE` on both commands.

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
