# OneDrive tray for Linux

This companion uses `ksni` (StatusNotifierItem over D-Bus) for the panel menu
and GTK 4 for the activity window. It runs independently of the FUSE processes.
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

Click the cloud to open the menu. Choose **View activity** to see the window,
or pass `-- --show` to `cargo run`. Running the app again opens the existing
window. With a tray, closing the window hides it. Without a tray, the window
opens automatically and closing it quits the app.

Plasma and Ubuntu's AppIndicators support StatusNotifierItem. On stock
GNOME, enable [AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/)
if you want the panel icon.

## Menu and status

- The cloud shows a gray dash for stopped, a green check for mounted, a blue
  arrow during transfers, amber for offline or unsynced items, and a red
  warning for conflicts, interrupted edits or unreadable status. A green
  check describes the local mount; it does not certify cloud availability.
- **Open folder** opens a mounted directory in the default file manager.
  The profile menu offers start, stop and restart for installed user services.
  For a stopped profile with a saved mountpoint and keyring sign-in, **Install
  login service** offers to start it now and at login.
- **Add profile** accepts a new profile name and optionally a SharePoint site
  URL. Setup, Microsoft sign-in and library selection continue in the CLI
  in a terminal. Have your [application ID](../docs/setup.md#register-a-microsoft-application)
  ready. The tray tries `xdg-terminal-exec`, `x-terminal-emulator`,
  `gnome-terminal`, `konsole` and `xterm`.

The app discovers default and named profiles using the CLI's configuration
and state directories. It reads `activity.sock` and counts unsynced edits in
the SQLite journal with a read-only connection. Counts include files and
folders across the whole profile. Byte totals cover the current mount
session. The monitor checks every three seconds with a live profile and
every ten seconds otherwise; opening the menu or selecting **Refresh**
requests a fresh check.

An ad hoc mount with a custom `--state` directory is still listed under
**Open folder**. For its activity counters, launch the tray with the same
`ONEDRIVE_FUSE_STATE` base directory or save `state` in the profile.
User services use their saved settings regardless of that environment variable.

## Optional desktop launcher

Put both binaries in the same directory on your desktop session's `PATH`:

```sh
cargo install --locked --path .
cargo install --locked --path gui
install -Dm644 gui/io.github.ocdi.OneDriveFuse.desktop \
  "${XDG_DATA_HOME:-$HOME/.local/share}/applications/io.github.ocdi.OneDriveFuse.desktop"
```

The launcher opens **OneDrive Activity**. Installing it does not enable
autostart or install any mount services.

## Tests

```sh
cargo test --locked --manifest-path gui/Cargo.toml
```

The tests use temporary profiles, SQLite journals and local sockets. They
require neither a graphical session nor a Microsoft account.
