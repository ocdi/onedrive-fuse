//! A sharing link selects a folder, never a drive root.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

pub(super) fn endpoint_for_link(raw: &str) -> Result<String> {
    let link = sharing::sharing_url(&Value::String(raw.into()))
        .context("Expected an HTTPS OneDrive or SharePoint sharing link")?;
    Ok(format!(
        "{GRAPH}/shares/u!{}/driveItem",
        URL_SAFE_NO_PAD.encode(link)
    ))
}

// Graph may unescape a personal item ID in the next page URL. Compare
// individual segments so an escaped slash cannot change the route.
fn same_page_path(url: &str, expected: &str) -> bool {
    let Some((base, _)) = url.split_once('?') else {
        return false;
    };
    let decode = |part: &str| percent_encoding::percent_decode_str(part).collect::<Vec<_>>();
    graph_url(url)
        && !url.contains('#')
        && base
            .split('/')
            .map(decode)
            .eq(expected.split('/').map(decode))
}

impl Graph {
    /// Use a fresh sign-in. The shares endpoint needs Files.ReadWrite even for
    /// metadata. Files.Read.All permits reads of items shared by other users.
    pub fn open_link(
        client_id: String,
        tenant: &str,
        raw: &str,
        confirm: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Box<dyn Drive>> {
        let url = endpoint_for_link(raw)?;
        validate_settings(&client_id, tenant, "/")?;
        let graph = Self::authenticate(
            client_id,
            tenant,
            false,
            "Files.ReadWrite Files.Read.All offline_access",
            None,
            SignIn::from(true),
        )?;
        graph.resolve_link(&url, confirm)
    }

    pub(super) fn resolve_link(
        mut self,
        url: &str,
        confirm: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Box<dyn Drive>> {
        let (drive, id, name) = self.preview_link(url)?;
        confirm(&name)?;
        self.open_folder_id(&drive, &id)?;
        Ok(Box::new(LinkFolder(self)))
    }

    fn preview_link(&self, url: &str) -> Result<(String, String, String)> {
        let request = self
            .request(Method::GET, url)?
            .header("Prefer", "redeemSharingLinkIfNecessary");
        // Graph error messages can include the reversible sharing token.
        let row: Value = self.send("preview_link", request)
            .and_then(|r| Ok(r.json()?))
            .map_err(|_| anyhow::anyhow!("Cannot preview this link. Check sign-in, permissions, connectivity and link expiry."))?;
        let drive = text(&row["parentReference"], "driveId")?;
        let id = text(&row, "id")?;
        shared::address(drive, id)?;
        shared::check_folder(&row, drive, id)
            .context("Expected a shared folder, not a file or shortcut")?;
        let name = text(&row, "name")?;
        ensure!(valid_name(name), "Invalid shared folder name");
        Ok((drive.into(), id.into(), name.into()))
    }

    fn open_folder_id(&mut self, drive: &str, id: &str) -> Result<String> {
        let root = shared::address(drive, id)?;
        let direct = self
            .get("open_link_folder", &root)
            .context("Open the invitation in OneDrive first, then retry with the same account")?;
        shared::check_folder(&direct, drive, id)?;
        *self.sharepoint.lock() = transfer::SharePoint::from_drive(&direct);
        self.base = format!("{GRAPH}/drives/{}", encode(drive));
        self.drive_id = drive.into();
        self.root = root;
        Ok(text(&direct, "name")?.into())
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkTarget {
    drive: String,
    folder: String,
    user: String,
}

pub enum LinkSource<'a> {
    New(&'a str),
    Saved(&'a LinkTarget),
}

impl LinkFolder {
    pub fn login(
        client_id: String,
        tenant: &str,
        source: LinkSource<'_>,
        write: bool,
        remember: Option<&Path>,
        prompt: SignIn,
    ) -> Result<(Self, LinkTarget, String)> {
        validate_settings(&client_id, tenant, "/")?;
        Self::connect(source, write, |scope| {
            Graph::authenticate(client_id, tenant, write, scope, remember, prompt)
        })
    }

    pub(super) fn connect(
        source: LinkSource<'_>,
        write: bool,
        authenticate: impl FnOnce(&'static str) -> Result<Graph>,
    ) -> Result<(Self, LinkTarget, String)> {
        let url = match source {
            LinkSource::New(raw) => Some(endpoint_for_link(raw)?),
            LinkSource::Saved(target) => {
                shared::address(&target.drive, &target.folder)?;
                None
            }
        };
        let mut graph = authenticate(if write {
            "User.Read Files.ReadWrite.All offline_access"
        } else if url.is_some() {
            "User.Read Files.ReadWrite Files.Read.All offline_access"
        } else {
            "User.Read Files.Read.All offline_access"
        })?;
        let me = graph.get("link_user", &format!("{GRAPH}/me?$select=id"))?;
        let user = text(&me, "id")?;
        ensure!(!user.is_empty(), "Missing Microsoft account ID");
        let target = match source {
            LinkSource::New(_) => {
                let (drive, folder, _) =
                    graph.preview_link(&url.context("Missing sharing link")?)?;
                LinkTarget {
                    drive,
                    folder,
                    user: user.into(),
                }
            }
            LinkSource::Saved(target) => {
                ensure!(
                    target.user == user,
                    "Sign in with the account that created this shared folder profile"
                );
                target.clone()
            }
        };
        let name = graph.open_folder_id(&target.drive, &target.folder)?;
        graph.library_user = Some(target.user.clone());
        graph.shared_writes = write;
        graph.link_root = write.then(|| target.folder.clone());
        Ok((Self(graph), target, name))
    }

    pub fn remember_after_bind<T>(
        &mut self,
        state: &Path,
        publish: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.0
            .remember_after_bind(state, self.0.shared_writes, publish)
    }
}

// A link profile binds the cache to this folder and user, never the owner's
// entire drive. No drive-wide delta or nested shortcuts are exposed.
pub struct LinkFolder(Graph);

impl LinkFolder {
    fn writer(&self, path: &str, version: Option<&Version>) -> Result<&Graph> {
        ensure!(self.0.link_root.is_some(), error(libc::EROFS));
        ensure!(
            path.strip_prefix('/')
                .is_some_and(|p| p.split('/').all(valid_name)),
            error(libc::EINVAL)
        );
        if let Some(version) = version {
            ensure!(single_tag(&version.etag), error(libc::ESTALE));
            shared::address(&self.0.drive_id, &version.id)?;
        }
        Ok(&self.0)
    }

    fn metadata(&self, path: &str, version: &Version) -> Result<(Value, Item)> {
        let url = endpoint(&self.0.root, path, "");
        let row = self.0.get("link_file", &url)?;
        shared::check_member(&row, &self.0.drive_id, split(path).1)?;
        let remote = item(&row)?;
        check(Some(&remote), Some(version))?;
        ensure!(row["file"].is_object(), error(libc::ESTALE));
        Ok((row, remote))
    }
}

impl Drive for LinkFolder {
    fn identity(&self) -> String {
        self.0.identity()
    }
    fn save_login(&self) -> Result<()> {
        self.0.save_login()
    }
    fn connectivity(&self) -> Option<&Arc<crate::drive::Connectivity>> {
        self.0.connectivity()
    }
    fn probe_connection(&self) -> Result<()> {
        self.0.probe_connection()
    }
    fn auth_issue(&self) -> Option<Issue> {
        self.0.auth_issue()
    }
    fn list(&self, path: &str) -> Result<Listing> {
        let expected = endpoint(&self.0.root, path, "/children");
        let (items, _) = shared::inspect_children(
            &self.0.root,
            path,
            &self.0.drive_id,
            false,
            false,
            |url| {
                ensure!(
                    same_page_path(url, &expected),
                    "Unexpected shared folder page"
                );
                self.0.get("list_children", url)
            },
            |_| {},
        )?;
        Ok(items)
    }
    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()> {
        self.download_checked(path, version, dest, &|| Ok(()))
    }
    fn download_checked(
        &self,
        path: &str,
        version: &Version,
        dest: &mut File,
        wanted: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        wanted()?;
        let (row, remote) = self.metadata(path, version)?;
        self.0.download_body(&row, remote.size, dest, wanted)?;
        wanted()?;
        self.metadata(path, version)?;
        Ok(())
    }
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        self.read_range_checked(path, item, offset, dest, &|| Ok(()))
    }
    fn read_range_checked(
        &self,
        path: &str,
        item: &Item,
        offset: u64,
        dest: &mut [u8],
        wanted: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        wanted()?;
        let version = item.version.as_ref().context("Missing range version")?;
        let (row, remote) = self.metadata(path, version)?;
        ensure!(remote.size == item.size, error(libc::ESTALE));
        wanted()?;
        self.0
            .fetch_range(&row, remote.size, offset, dest, true, wanted)?;
        wanted()?;
        self.metadata(path, version)?;
        Ok(())
    }
    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        self.writer(path, version)?.upload(path, version, source)
    }
    fn upload_with_lock(
        &self,
        path: &str,
        version: Option<&Version>,
        source: &Path,
        parent_id: Option<&str>,
        locked: Option<&UploadContent>,
    ) -> Result<Item> {
        self.writer(path, version)?
            .upload_with_lock(path, version, source, parent_id, locked)
    }
    fn cleanup_locked_upload(&self, err: &anyhow::Error) {
        if self.0.link_root.is_some() {
            self.0.cleanup_locked_upload(err)
        }
    }
    fn set_modified(&self, path: &str, version: &Version, time: SystemTime) -> Result<Item> {
        self.writer(path, Some(version))?
            .set_modified(path, version, time)
    }
    fn mkdir(&self, path: &str) -> Result<()> {
        self.create_folder(path).map(drop)
    }
    fn create_folder(&self, path: &str) -> Result<Item> {
        self.writer(path, None)?.create_folder(path)
    }
    fn rename(
        &self,
        from: &str,
        to: &str,
        version: &Version,
        replace: Option<Replacement<'_>>,
    ) -> Result<Item> {
        let graph = self.writer(from, Some(version))?;
        self.writer(to, replace.as_ref().map(|r| r.target))?;
        graph.rename(from, to, version, replace)
    }
    fn remove_file(&self, path: &str, version: &Version) -> Result<()> {
        self.writer(path, Some(version))?.remove_file(path, version)
    }
    fn remove_dir(&self, path: &str, version: &Version) -> Result<()> {
        self.writer(path, Some(version))?.remove_dir(path, version)
    }
}

#[test]
fn link_listing_stays_in_selected_folder() {
    let expected = format!("{GRAPH}/drives/a/items/a%211:/team:/children");
    assert!(same_page_path(
        &format!("{GRAPH}/drives/a/items/a!1:/team:/children?skip=2"),
        &expected
    ));
    for other in [
        "a/items/a!1:/other:/children",
        "a/root/children",
        "b/items/a!1:/team:/children",
    ] {
        assert!(!same_page_path(
            &format!("{GRAPH}/drives/{other}?skip=2"),
            &expected
        ));
    }
}
