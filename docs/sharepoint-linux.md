# Mount SharePoint Online on Linux

Use a work or school account to open a SharePoint document library in your
Linux file manager. Each library gets its own profile and local folder.

## Find the site address

Open the library in your browser. For a page such as
`https://contoso.sharepoint.com/sites/Design/Shared%20Documents/Forms/AllItems.aspx`,
enter only `https://contoso.sharepoint.com/sites/Design`. Keep the site name,
remove the library path and query string, and avoid sharing links.

## Choose a library

If your release asks for an Application (client) ID under **Sign-in options**,
use the [public ID in the setup guide](setup.md) or your organization's ID.

1. [Install OneDrive Fuse](https://onedrive-fuse.ocdi.au/download) and open **OneDrive Activity → Add profile → SharePoint Online**.
2. Enter the site address. Choose an empty local folder outside other sync folders and leave access **Read only**.
3. Sign in with your work or school account. Select the document library when prompted.
4. Choose `/` for the whole library or select a folder within it. Leave the offline download option off for on-demand access.
5. Review the profile, select **Finish → Open folder** and check that you can read a familiar document.

## If your organization requires approval

Library discovery requests `Sites.Read.All`. If consent is blocked, ask your
administrator about approved applications. If you already know the library's
drive ID, [terminal setup with a drive ID](setup.md#sharepoint-online) skips
site discovery. Your account still needs access to the library.

For a folder someone shared with you through OneDrive, see
[shared folder shortcuts](sharing.md#incoming-shortcuts).
