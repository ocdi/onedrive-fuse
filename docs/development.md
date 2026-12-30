# Build and test from source

## Build the client

Use Linux, Rust 1.89 or later, Cargo, a C compiler for bundled SQLite,
`fusermount3` and access to `/dev/fuse`. On Debian and Ubuntu the system
packages are `build-essential` and `fuse3`. From the repository root:

```sh
cargo build --locked
target/debug/onedrive-fuse --help
```

Use `target/debug/onedrive-fuse` wherever the guides say `onedrive-fuse`,
or install the CLI on your `PATH` with `cargo install --locked --path .`.
See the [GTK app](../gui/README.md#run-from-the-checkout) for its separate
build and tests, and [Linux packages](../packaging/README.md) for distribution.

Run `./update.sh` to [refresh an installed mount service](profiles.md#upgrade-an-installed-service)
and the existing tray and user Nautilus extension. Use `--profile work` for
a named service, `--service-only` to skip GTK, or `--desktop-only` to update
the tray and install the extension without touching a mount. Add `--release`
for optimized builds.

## Try a local mount

This example uses a temporary directory as the drive. It needs no Microsoft
account. The local backend skips symlinks and **changes the test directory
directly**. Keep the mount, test drive and state directories separate.
Use your regular user account.

```sh
demo=$(mktemp -d)
mkdir "$demo/remote" "$demo/mnt"
echo "Hello from the drive" > "$demo/remote/notes.txt"
target/debug/onedrive-fuse --state "$demo/state" mount "$demo/mnt" \
    --local "$demo/remote" --write &
client=$!
```

After the mount starts, run these commands in the same shell:

```sh
ls -l "$demo/mnt"
ls -A "$demo/state/files"       # empty: listing fetched only metadata
cat "$demo/mnt/notes.txt"
ls -A "$demo/state/files"       # one cached range
echo "Edited through FUSE" >> "$demo/mnt/notes.txt"
mv "$demo/mnt/notes.txt" "$demo/mnt/ideas.txt"
cat "$demo/remote/ideas.txt"
fusermount3 -u "$demo/mnt"
wait "$client"
target/debug/onedrive-fuse --state "$demo/state" status
```

## Run tests

See the [upstream regression audit](upstream-audit.md) for the reports behind
specific checks and scenarios that still need a reproduction.

```sh
cargo test --locked
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
```

With the [Nautilus Python loader](nautilus.md#enable-the-extension) installed,
run the extension tests without a display or a Microsoft account:

```sh
/usr/bin/python3 -B nautilus/test_status.py
/usr/bin/python3 -B tests/test_update.py
```

These additional integration tests exercise real Linux FUSE mounts against
temporary drives and the Secret Service in a private D-Bus session with
GNOME Keyring:

```sh
cargo test --locked --test mount -- --ignored
cargo test --locked --test scope -- --ignored
cargo test --locked --lib fs::thumbnails -- --include-ignored  # also needs gio, xvfb-run, xauth, dbus-run-session and nautilus
cargo test --locked --lib secret_service_profiles -- --ignored  # also needs secret-tool (libsecret-tools)
```

## Live Graph delta test

Use an **unmounted** profile with a remembered sign-in. Point the test at
that profile's own state directory. It checks the bound root or folder,
requests a fresh cursor, then follows it. The test can refresh the keyring
login. It leaves the cached cursor and OneDrive files unchanged.

```sh
ONEDRIVE_TEST_PROFILE_STATE="$HOME/.local/state/onedrive-fuse/profiles/personal" \
ONEDRIVE_TEST_CREDENTIAL=write \
cargo test --locked --features live-tests --lib live_delta_round_trip -- --ignored
```

Omit `ONEDRIVE_TEST_CREDENTIAL` for the read-only sign-in. For SharePoint,
also set `ONEDRIVE_TEST_DRIVE_ID` to the saved `drive_id`. The test checks
the user and library against the cache binding.

For a OneDrive root profile with shared folders enabled, use the same
environment with `cargo test --locked --features live-tests --lib
live_shared_folder_delta -- --ignored --nocapture`. This separate metadata
test can run while mounted. It checks the account binding, verifies the
shortcuts and requests and follows a fresh folder cursor per distinct
destination. It reports how many succeeded without saving tokens or
changing the mounted cache. A quiet round trip checks endpoint support;
testing propagation of edits takes a second account.

Personal sign-in, range reads, uploads, renames and a delta cursor round
trip have been observed live. Local tests cover write-back, SharePoint
discovery and transfer authentication. See the [roadmap](../ROADMAP.md)
for work remaining on work accounts and SharePoint.

## Implementation references

The independent Rust implementation uses public Microsoft Graph APIs for
[listing children](https://learn.microsoft.com/en-us/graph/api/driveitem-list-children?view=graph-rest-1.0),
[downloads](https://learn.microsoft.com/en-us/graph/api/driveitem-get-content?view=graph-rest-1.0),
[moving and renaming](https://learn.microsoft.com/en-us/graph/api/driveitem-move?view=graph-rest-1.0),
[recycling files](https://learn.microsoft.com/en-us/graph/api/driveitem-delete?view=graph-rest-1.0),
[upload sessions](https://learn.microsoft.com/en-us/graph/api/driveitem-createuploadsession?view=graph-rest-1.0)
and [PUT content](https://learn.microsoft.com/en-us/graph/api/driveitem-put-content?view=graph-rest-1.0).
The [Linux sync client's architecture](https://github.com/abraunegg/onedrive/blob/master/docs/client-architecture.md)
and [Graph delta API](https://learn.microsoft.com/en-us/graph/api/driveitem-delta?view=graph-rest-1.0)
are useful references for incremental tracking. This project contains no
copied client code.

[Back to the README](../README.md)
