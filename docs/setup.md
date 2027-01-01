# Connect to OneDrive or SharePoint

The [Linux packages](../packaging/README.md) include the CLI and desktop
app. You can also [build from source or try a local directory](development.md).
Run setup and mounts as your regular Linux user. You need `fusermount3`,
access to `/dev/fuse` and an empty mount directory outside any existing
sync tree.

Before signing in, see the [privacy policy](https://pilvora.ocdi.au/privacy) for what the
client sends to Microsoft, stores locally and keeps after sign-out.

Microsoft sign-in may still show **OneDrive Fuse**, the previous name of Pilvora.
New installations use the public application
`9643f2f6-6b3c-42c3-a52e-5e00d5bd2f96`. You can [go straight to setup](#set-up-a-onedrive-profile).
If your organization requires approval, give your administrator this ID
and the permissions below. Existing profiles keep their registration.

The project maintainer manages this public registration in Microsoft Entra.
It uses device code sign-in and the `http://localhost` desktop redirect
for browser sign-in. Domain verification and [publisher verification](https://learn.microsoft.com/en-us/entra/identity-platform/publisher-verification-overview)
are separate. Tenant policies can still require administrator approval.
For older clients that prompt for an ID, paste the public ID above.

## Change the registration for an existing profile

Keep the same OneDrive account or SharePoint library. To use a different
drive, create a new profile. Stop the mount and its login service first.

In **Configure profile → Account → Sign-in options**, change the
application ID or tenant. Choose **Review changes**, then **Save** and
sign in when prompted. Cancelling before saving leaves the previous
settings and remembered sign-in in place.

For CLI setup, remove the old remembered sign-ins first. For example, to
switch the `work` profile to an organization’s public app, replace the
placeholders below with its application and directory IDs.

```sh
pilvora --profile work logout
pilvora --profile work setup --client-id APP_ID --tenant DIRECTORY_ID
```

Omit `--profile work` for the default profile. [Logout](profiles.md#remembered-sign-in)
removes both access modes’ saved sign-ins and upload session URLs. It keeps
the profile, cache and pending edits.

Before the next interactive mount, unset `PILVORA_CLIENT_ID` and
`PILVORA_TENANT` or update them to match the new registration. These
environment variables override the values saved by setup. Sign in when
prompted during service installation or the next interactive mount.

## Register a Microsoft application

This is optional. You can also use a public client ID supplied by your
organization. To create your own:

1. In the [Microsoft Entra admin center](https://entra.microsoft.com/),
   open **App registrations → New registration** and give the app a name
   you will recognize at sign-in, such as `Pilvora`. To support personal and
   work accounts, choose **Accounts in any organizational directory and
   personal Microsoft accounts**, then select **Register**.
2. Under **Authentication**, enable **Allow public client flows** for
   [device code sign-in](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-device-code).
   You do not need a client secret.
3. Under **API permissions**, add the Microsoft Graph **delegated**
   permissions for your account and access mode:

   | Target | Read-only | Writable |
   | --- | --- | --- |
   | OneDrive Personal or Business | `Files.Read` | `Files.ReadWrite` |
   | [Shared folder link](sharing.md#mount-a-folder-from-a-link) | `Files.ReadWrite` for initial lookup, `Files.Read.All` for shared reads, `User.Read` for saved profiles | `User.Read`, `Files.ReadWrite.All` (immediate uploads only) |
   | OneDrive with [shared shortcuts](sharing.md) | `Files.Read.All` | `Files.ReadWrite.All` |
   | SharePoint library by drive ID | `User.Read`, `Files.Read.All` | `User.Read`, `Files.ReadWrite.All` |
   | SharePoint library by site URL | `User.Read`, `Files.Read.All`, `Sites.Read.All` | `User.Read`, `Files.ReadWrite.All`, `Sites.Read.All` |

4. In **Overview**, copy the **Application (client) ID**. A single-tenant
   registration also needs the **Directory (tenant) ID**. They are separate
   values.

The client requests `offline_access` to refresh tokens during a mount.
An organization may block device sign-in or require administrator consent.
Choosing a subfolder limits what appears in the mount; the delegated grants
can cover other content the signed-in user can access. The client uses the
global Microsoft Graph endpoint and signs in independently of
`abraunegg/onedrive`.

## Optional browser sign-in

New desktop profiles using the built-in registration default to browser
sign-in. To use it with a custom registration, configure its redirect URI:

1. Open **Authentication → Add a platform → Mobile and desktop applications**.
   If that platform is already present, edit its redirect URIs.
2. Enter **`http://localhost`** and save. Leave out the port and path.
   The predefined `nativeclient` and LiveSDK addresses serve other clients.
   [Microsoft's desktop guidance](https://learn.microsoft.com/en-us/entra/identity-platform/scenario-desktop-app-configuration#add-a-platform-redirect-uri)
   specifies `http://localhost` for the system browser.
3. In **Add profile**, expand **Advanced settings** (for **Configure profile**,
   use **Sign-in options**),
   check **Sign in with browser instead of a device code**, then select
   **Sign in with Microsoft** (**Continue** for an existing profile). Choose the account
   on this computer and return to the profile wizard to finish. For an existing
   profile, choose its original account.

This requests a fresh sign-in for this wizard session. **Remember sign-in**
still controls keyring storage. The helper [uses PKCE](adr/0010-browser-sign-in.md)
and listens only on the local computer, on a free port. The listener closes
after the callback, on **Back** or **Cancel**, or after five minutes.
Avoid sharing either browser address. If your browser runs on another
machine or the registration lacks the callback, leave the option unchecked
to use a device code. Terminal sign-in uses device codes.

## Set up a OneDrive profile

In **Pilvora → Add profile**, leave **Advanced settings** unchanged
to accept the suggested ID. The [desktop wizard](../gui/README.md#set-up-a-profile)
can reuse the ID from your default profile. Set a different default in
[General settings](../gui/README.md#general-settings) or override it for
one account in **Advanced settings**. Each account signs in separately.

For terminal setup, run:

```sh
pilvora setup
```

Fresh OneDrive setup mounts the whole drive on demand. Press Enter to
accept a default. Use `pilvora setup --advanced` to choose a remote
folder, registration, cache policy or log file. Existing profiles and
SharePoint always use the detailed prompts. If only the cache remains,
select the original remote folder during recovery.

- **Client ID and tenant (advanced):** press Enter to keep the suggested ID
  or supply `setup --client-id ID --tenant TENANT`. `common` accepts
  both account types with a compatible registration. Use `consumers` for
  personal accounts, `organizations` for work or school, or your directory
  ID for a single-tenant app.
- **OneDrive folder:** choose `/` for the entire drive or an existing folder
  such as `/Documents`. **Local mount directory** is where that folder will
  appear on Linux. Setup suggests `~/OneDrive - NAME` for OneDrive.
- **Access:** new profiles default to [write-back](filesystem.md#choose-a-write-mode).
  Saves upload in the background and deletions affect OneDrive. Choose
  `read-only` to browse and download without changing files.
- **Remember sign-in:** choose yes to store the refresh token in the
  [desktop keyring](profiles.md#remembered-sign-in). Leave logging off unless needed.
- **Local cache:** new profiles aim to keep 10% of the local disk free.
  In terminal setup enter `15%` to keep more space free or `1024` for a
  fixed 1 GiB [clean cache limit](cache.md#local-disk-space).
- **Start at login:** with remembered sign-in, setup can install a
  [systemd user service](profiles.md#start-at-login). The installer checks
  sign-in and starts the mount immediately.

If you skipped the service, start the mount in the foreground:

```sh
pilvora mount
```

When prompted, open the Microsoft sign-in page, enter the device code and
select the intended account. Browse the local directory in your file
manager. Check [sign-in errors](diagnostics.md#microsoft-sign-in-errors)
if Microsoft rejects the request.

To unmount, close open files and tabs and leave the mounted directory in
all shells. Press Ctrl+C in the foreground terminal or run
`fusermount3 -u "$HOME/OneDrive - default"` using your actual path. For a service,
run `pilvora service stop`. Wait for the client to finish and check
`pilvora status` for unsynced changes.

## Personal and work accounts

Give each account its own profile and mount directory. For example, keep
the default profile for personal files and add a work profile:

```sh
pilvora --profile work setup
```

Choose a different mountpoint, such as `~/OneDriveWork`. If you skipped
login startup, run `pilvora --profile work mount` in another terminal.
The name `work` selects a [separate configuration and cache](profiles.md);
it does not select a tenant. Use the same name for every command.

## SharePoint Online

Use a new profile per document library. Verify the [delegated permissions](#register-a-microsoft-application)
and use a work or school account. To discover libraries on a site:

```sh
pilvora --profile engineering setup \
    --sharepoint https://contoso.sharepoint.com/sites/Engineering
```

1. Supply the **site URL**, such as `https://contoso.sharepoint.com/teams/Design`.
   Remove any library path, page name, sharing link or query string.
2. Keep `organizations` or enter your directory ID. Choose `/` for the
   whole library or a folder within it such as `/General`. Choose `read-only`
   if you don't want edits and deletions to affect the team library.
3. Sign in and choose a document library by number. Setup saves its Graph
   `drive_id` and suggests `~/SharePoint/engineering`. Later mounts skip
   site discovery even if the library was renamed.
4. Enable the login service or run `pilvora --profile engineering mount`.

If you know the **drive ID**, use `setup --drive-id 'b!…'` in place of
`setup --sharepoint URL`. This skips the `Sites.Read.All` request and
defers sign-in until service installation or first use. `mount`, `cache pin`
and `sync` also accept `--drive-id` for use without saved settings.

The cache, change cursor and queued edits are bound to the Graph user and
library. Use a new profile if either changes. You can [change folders](cache.md#changing-the-mounted-folder)
within the same library. Offline access uses previously stored data without
checking current permissions. Use storage approved for this data.
Cross-drive folder shortcuts support experimental [online browsing and editing](sharing.md).
SharePoint lists and on-premises sites are unsupported. Graph normally omits folder `cTag` values on SharePoint,
so [removing empty remote folders](filesystem.md#remove-files-and-folders) is unavailable.

SharePoint discovery and transfer authentication have local test coverage
and still need verification with a Microsoft 365 tenant. Microsoft is
[retiring pre-authenticated transfer URLs](https://devblogs.microsoft.com/microsoft365dev/pre-authenticated-tempauth-urls-are-retiring-move-to-microsoft-entra-id-tokens-before-april-1-2027/)
starting April 1, 2027. The client uses signed links directly. For transfers
requiring authorization at the drive's SharePoint host, it requests a
separate token using that host's existing delegated grants. You may need
consent for equivalent **SharePoint Online** permissions. The Graph token
is never sent to the SharePoint host.

## Try a single folder without saving a profile

Create `FuseTest` in OneDrive first. This Bash example uses a fresh profile
name, an empty local directory and a foreground read-only mount:

```sh
mkdir -p "$HOME/OneDriveTest"
pilvora --profile personal-test mount "$HOME/OneDriveTest" \
    --tenant common --folder /FuseTest
```

Choose your personal account in the browser. To override the built-in ID,
pass `--client-id ID` or set `PILVORA_CLIENT_ID`. The cache persists after unmounting.
Repeat one-off options on subsequent runs or use `setup` to save them.
Omit `--folder` on a fresh profile to mount the entire drive.

[Back to the README](../README.md)
