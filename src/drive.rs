use anyhow::{Result, bail, ensure};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tempfile::NamedTempFile;

pub use crate::connectivity::Connectivity;

pub fn error(code: i32) -> anyhow::Error {
    io::Error::from_raw_os_error(code).into()
}

/// A server delay that outlasted the inline HTTP retries.
#[derive(Debug)]
pub(crate) struct RetryAfter(pub Duration);

/// The connection failed before the namespace mutation could be sent.
/// Never attach this to an ambiguous PATCH, POST or DELETE response.
#[derive(Debug)]
pub(crate) struct NamespaceDeferred(pub Duration);

impl std::fmt::Display for NamespaceDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waiting for a connection before sending the change")
    }
}

pub(crate) fn interrupted(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>()
        .and_then(io::Error::raw_os_error)
        == Some(libc::ENETDOWN)
        || err
            .downcast_ref::<reqwest::Error>()
            .is_some_and(crate::connectivity::transport_failure)
}

pub(crate) fn before_mutation(err: anyhow::Error) -> anyhow::Error {
    if let Some(delay) = err.downcast_ref::<RetryAfter>() {
        let delay = delay.0;
        err.context(NamespaceDeferred(delay))
    } else if interrupted(&err) {
        err.context(NamespaceDeferred(Duration::ZERO))
    } else {
        err
    }
}

/// Locally chosen listing backoff when Graph did not supply a deadline.
#[derive(Debug)]
pub(crate) struct ListingBackoff(pub Duration);

impl std::fmt::Display for ListingBackoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Temporary listing backoff")
    }
}

#[derive(Debug)]
pub(crate) struct FolderChanged;

impl std::fmt::Display for FolderChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Selection changed")
    }
}

/// The original destination folder has disappeared or changed identity.
#[derive(Debug)]
pub(crate) struct UploadParentChanged;

impl std::fmt::Display for UploadParentChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Original upload folder missing or replaced")
    }
}

/// The backend knows that this attempt could not have committed file
/// content. Never infer this from a transport error at the journal layer.
#[derive(Debug)]
pub(crate) struct UploadDeferred(pub Duration);

impl std::fmt::Display for UploadDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Upload waiting for connection")
    }
}

impl std::fmt::Display for RetryAfter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Retry after {} seconds", self.0.as_secs())
    }
}

/// The server explicitly refused an upload because the file was locked.
/// An ordinary EBUSY or an ambiguous transport failure is not sufficient.
#[derive(Debug)]
pub struct UploadLocked(pub Duration);

/// Remote content verified against the original version before a lock refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadContent {
    pub(crate) tag: String,
    pub(crate) size: i64,
}

impl std::fmt::Display for UploadContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Verified remote content before lock")
    }
}

impl std::fmt::Display for UploadLocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("File locked online")
    }
}

pub fn space(path: &Path) -> Result<(u64, u64)> {
    let s = rustix::fs::statvfs(path)?;
    Ok((
        s.f_blocks.saturating_mul(s.f_frsize),
        s.f_bavail.saturating_mul(s.f_frsize),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Version {
    pub id: String,
    pub etag: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Item {
    pub version: Option<Version>,
    /// Optional identity of the file contents, independent of metadata edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Box<FileContent>>,
    /// None means the snapshot has no preview information. A checked file
    /// without a usable preview must remain distinct from a legacy entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_thumbnail: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    pub folder: bool,
    pub size: u64,
    #[serde(with = "timestamp")]
    pub modified: SystemTime,
}

pub(crate) mod timestamp {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::SystemTime;
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};

    pub fn serialize<S: Serializer>(time: &SystemTime, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(
            &OffsetDateTime::from(*time)
                .format(&Rfc3339)
                .map_err(serde::ser::Error::custom)?,
        )
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SystemTime, D::Error> {
        OffsetDateTime::parse(&String::deserialize(d)?, &Rfc3339)
            .map(Into::into)
            .map_err(serde::de::Error::custom)
    }
}

impl Item {
    pub fn local(file: &File) -> Result<Self> {
        let m = file.metadata()?;
        Ok(Self {
            version: None,
            content: None,
            has_thumbnail: None,
            shared: false,
            folder: false,
            size: m.len(),
            modified: m.modified()?,
        })
    }
}

pub type Listing = BTreeMap<String, Item>;

/// Only validated file metadata belongs in persistent directory snapshots.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileContent {
    pub(crate) tag: Option<String>,
    pub(crate) sha1: Option<String>,
    pub(crate) quick_xor: Option<String>,
}

/// Transient verification data. Never persist Graph responses or URLs.
#[derive(Default)]
pub struct FileHashes {
    pub sha1: Option<String>,
    pub quick_xor: Option<String>,
}

pub struct VerificationListing {
    pub items: Listing,
    pub shortcuts: Shortcuts,
    pub hashes: BTreeMap<String, FileHashes>,
}

/// An alias in this drive and a folder in another drive. Never use the
/// latter's ID in this drive's file, change tracking or write APIs.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Shortcut {
    pub id: String,
    pub drive: String,
    pub folder: String,
    #[serde(skip)]
    pub destination: String,
    #[serde(skip)]
    pub owner: Option<String>,
}

pub type Shortcuts = BTreeMap<String, Shortcut>;

pub(crate) const SMALL_SHARED_FILE: usize = 64 * 1024;

/// Single-use result of a shortcut check. Never persist or log the Graph
/// metadata: it can contain a signed download URL.
pub struct SharedRead {
    pub(crate) link: Shortcut,
    pub(crate) metadata: Option<Result<serde_json::Value>>,
}

impl SharedRead {
    /// The verified shortcut for a Drive implementing prepared_shared_range.
    pub fn shortcut(&self) -> &Shortcut {
        &self.link
    }
}

pub struct Change {
    pub id: String,
    pub parent: Option<String>,
    pub name: Option<String>,
    pub deleted: bool,
    /// Only complete ordinary files can be merged without a new listing.
    pub file: Option<Item>,
}

pub struct DeltaPage {
    pub changes: Vec<Change>,
    pub link: String,
    pub more: bool,
}

/// A change anywhere under one incoming shortcut. Owner rows are never
/// merged into the selected drive or used to authorize an operation.
pub struct SharedDelta {
    pub cursor: String,
    pub changed: bool,
}

/// A verified ancestor of a selected mount, in drive-root order.
pub struct Folder {
    pub name: String,
    pub id: String,
}

/// Replacing an existing file requires checking both versions. Graph needs
/// the complete source bytes to update the destination conditionally.
pub struct Replacement<'a> {
    pub target: &'a Version,
    pub contents: &'a Path,
}

pub trait Drive: Send + Sync {
    /// The selected remote root (including any account discriminator).
    fn identity(&self) -> String;
    /// Stable across mounts of different folders in the same drive.
    fn drive_identity(&self) -> String {
        self.identity()
    }
    /// Browser address of the selected remote folder, if available.
    fn web_url(&self) -> Option<&str> {
        None
    }
    fn recycle_bin_url(&self) -> Option<&str> {
        None
    }
    /// Resolve the selected item by mount-relative path on explicit request.
    fn item_url(&self, _path: &str) -> Result<String> {
        bail!(error(libc::EOPNOTSUPP))
    }
    /// None for unsupported backends, otherwise whether organization links apply.
    fn sharing(&self) -> Option<bool> {
        None
    }
    fn permissions(
        &self,
        _path: &str,
        _version: &Version,
    ) -> Result<Vec<crate::sharing::Permission>> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn grant(
        &self,
        _path: &str,
        _version: &Version,
        _grant: &crate::sharing::Grant,
    ) -> Result<crate::sharing::Reply> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn change_role(
        &self,
        _path: &str,
        _version: &Version,
        _permission: &crate::sharing::Permission,
        _role: crate::sharing::Direct,
    ) -> Result<()> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn revoke(
        &self,
        _path: &str,
        _version: &Version,
        _permission: &crate::sharing::Permission,
        _action: crate::sharing::Removal,
    ) -> Result<()> {
        bail!(error(libc::EOPNOTSUPP))
    }
    /// Resolve a current or legacy subfolder binding. Reject foreign
    /// identities before sending any request.
    fn folder_chain(&self, _identity: &str) -> Result<Vec<Folder>> {
        bail!("State belongs to another drive. Choose another --profile or --state.")
    }
    fn offline(&self) -> bool {
        false
    }
    /// Shared by all resources of an online mount. Explicit offline and
    /// local drives never start a network monitor.
    fn connectivity(&self) -> Option<&std::sync::Arc<Connectivity>> {
        None
    }
    fn disconnected(&self) -> bool {
        self.connectivity().is_some_and(|link| link.disconnected())
    }
    /// Lightweight authenticated read before resuming a paused write queue.
    fn probe_connection(&self) -> Result<()> {
        Ok(())
    }
    fn auth_issue(&self) -> Option<crate::auth_status::Issue> {
        None
    }
    fn quota(&self) -> Result<Option<(u64, u64)>> {
        Ok(None)
    }
    fn remove_dir(&self, _path: &str, _version: &Version) -> Result<()> {
        bail!(error(libc::ENETDOWN))
    }
    /// Only the separately confirmed desktop action may recycle a nonempty
    /// tree. In particular, never emulate it with recursive local removal.
    fn can_recycle_tree(&self) -> bool {
        false
    }
    fn recycle_tree(&self, _path: &str, _version: &Version) -> Result<()> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn delta_root(&self) -> Result<Option<String>> {
        Ok(None)
    }
    /// Short-lived Socket.IO capability for this drive. Never log this URL.
    fn notification_url(&self) -> Result<Option<String>> {
        Ok(None)
    }
    fn delta_page(&self, _link: Option<&str>) -> Result<DeltaPage> {
        bail!(error(libc::EOPNOTSUPP))
    }
    /// Persist a requested login only once the cache has verified the drive.
    fn save_login(&self) -> Result<()> {
        Ok(())
    }
    fn list(&self, path: &str) -> Result<Listing>;
    /// Bypass cached listings when a competing editor could have taken a lock.
    fn lock_exists(&self, path: &str) -> Result<bool> {
        let (parent, name) = split(path);
        Ok(self.list(parent)?.contains_key(name))
    }
    /// Checked pins and evictions must enumerate the folder selected by its parent.
    /// A backend without identity-bound enumeration must fail closed.
    fn list_folder_id(&self, _path: &str, _id: &str) -> Result<(Listing, Shortcuts)> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn verify_folder_id(&self, path: &str, id: &str) -> Result<()> {
        let (parent, name) = split(path);
        ensure!(
            self.list(parent)?.get(name).is_some_and(
                |item| item.folder && item.version.as_ref().is_some_and(|v| v.id == id)
            ),
            FolderChanged
        );
        Ok(())
    }
    fn verification_listing(&self, path: &str) -> Result<VerificationListing> {
        let (items, shortcuts) = self.list_with_shortcuts(path)?;
        Ok(VerificationListing {
            items,
            shortcuts,
            hashes: Default::default(),
        })
    }
    fn checked_file(&self, path: &str, version: &Version) -> Result<Item> {
        let (parent, name) = split(path);
        let item = self.list(parent)?.remove(name);
        check(item.as_ref(), Some(version))?;
        item.ok_or_else(|| error(libc::ESTALE))
    }
    fn list_with_shortcuts(&self, path: &str) -> Result<(Listing, Shortcuts)> {
        Ok((self.list(path)?, Shortcuts::new()))
    }
    fn verify_thumbnail_shortcut(&self, path: &str, link: &Shortcut) -> Result<()> {
        self.verify_shortcut(path, link)
    }

    /// Background listings may yield before any page. Never publish a prefix.
    fn prefetch_listing(
        &self,
        path: &str,
        folder_id: Option<&str>,
        allow: &dyn Fn() -> bool,
    ) -> Result<(Listing, Shortcuts)> {
        anyhow::ensure!(allow(), "Prefetch deferred");
        match folder_id {
            Some(id) => self.list_folder_id(path, id),
            None => self.list_with_shortcuts(path),
        }
    }
    fn verify_shortcut(&self, _path: &str, _link: &Shortcut) -> Result<()> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn prepare_shared_read(
        &self,
        alias: &str,
        link: &Shortcut,
        _probe: Option<&Item>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<SharedRead> {
        check()?;
        self.verify_shortcut(alias, link)?;
        Ok(SharedRead {
            link: link.clone(),
            metadata: None,
        })
    }
    /// None means this destination requires ordinary listing checks.
    fn shared_delta(&self, _link: &Shortcut, _cursor: Option<&str>) -> Result<Option<SharedDelta>> {
        Ok(None)
    }
    fn shared_children(&self, _link: &Shortcut, _path: &str, _folder_id: &str) -> Result<Listing> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn shared_thumbnail(&self, _link: &Shortcut, _path: &str, _item: &Item) -> Result<Vec<u8>> {
        bail!(error(libc::EOPNOTSUPP))
    }
    /// Verify the owner folder at this path and return a short-lived drive
    /// rooted at that exact folder ID. Never rebind the main drive cache.
    fn shared_parent(
        &self,
        _alias: &str,
        _link: &Shortcut,
        _path: &str,
        _folder_id: &str,
    ) -> Result<Box<dyn Drive>> {
        bail!(error(libc::EROFS))
    }
    /// Confirm the file at its current owner-relative path before admitting
    /// disk ranges from a previous mount. The caller verifies the shortcut.
    fn verify_shared_file(
        &self,
        _link: &Shortcut,
        _path: &str,
        _item: &Item,
        _check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn download_shared(
        &self,
        _read: SharedRead,
        _path: &str,
        _item: &Item,
        _dest: &mut File,
        _check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        bail!(error(libc::EOPNOTSUPP))
    }
    /// Fill `dest`. If the server ignored Range for a small shared file,
    /// also return the verified complete file for read-ahead and accounting.
    fn prepared_shared_range(
        &self,
        read: SharedRead,
        path: &str,
        item: &Item,
        offset: u64,
        dest: &mut [u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Vec<u8>>> {
        self.shared_range(&read.link, path, item, offset, dest, check)?;
        Ok(None)
    }
    /// Fill a verified range. Check that the caller still wants the data
    /// between network operations, especially before starting the download.
    fn shared_range(
        &self,
        _link: &Shortcut,
        _path: &str,
        _item: &Item,
        _offset: u64,
        _dest: &mut [u8],
        _check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()>;
    fn download_checked(
        &self,
        path: &str,
        version: &Version,
        dest: &mut File,
        wanted: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        wanted()?;
        self.download(path, version, dest)
    }

    fn enable_thumbnail_listings(&self, _limit: usize) {}

    /// Return a service-provided preview. Never fall back to reading the original.
    fn thumbnail(&self, _path: &str, _version: &Version) -> Result<Vec<u8>> {
        Err(error(libc::ENOTSUP))
    }
    /// Fill exactly `dest.len()` bytes from the specified version, or fail.
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()>;
    /// A remote implementation can stop between metadata, transfer and verification.
    fn read_range_checked(
        &self,
        path: &str,
        item: &Item,
        offset: u64,
        dest: &mut [u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        check()?;
        self.read_range(path, item, offset, dest)
    }
    /// None means create exclusively. Some means replace only this version.
    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item>;
    fn upload_in(
        &self,
        path: &str,
        version: Option<&Version>,
        source: &Path,
        _parent_id: Option<&str>,
    ) -> Result<Item> {
        self.upload(path, version, source)
    }
    fn upload_with_lock(
        &self,
        path: &str,
        version: Option<&Version>,
        source: &Path,
        parent_id: Option<&str>,
        _locked: Option<&UploadContent>,
    ) -> Result<Item> {
        self.upload_in(path, version, source, parent_id)
    }
    /// Only backends with persistent multipart sessions can recover an
    /// uncertain upload automatically. Never start a new upload in this mode.
    fn can_resume_upload(&self, _source: &Path) -> bool {
        false
    }
    fn upload_revision(
        &self,
        path: &str,
        version: Option<&Version>,
        source: &Path,
        parent_id: Option<&str>,
        locked: Option<&UploadContent>,
        resume_only: bool,
    ) -> Result<Item> {
        ensure!(!resume_only, "No resumable upload session");
        self.upload_with_lock(path, version, source, parent_id, locked)
    }
    /// Best-effort cleanup after the lock and local save are durable.
    fn cleanup_locked_upload(&self, _err: &anyhow::Error) {}
    fn set_modified(&self, _path: &str, _version: &Version, _time: SystemTime) -> Result<Item> {
        bail!(error(libc::EOPNOTSUPP))
    }
    fn mkdir(&self, path: &str) -> Result<()>;
    fn verify_folder(&self, path: &str, id: &str) -> Result<()> {
        if self
            .existing_folder(path)?
            .version
            .is_none_or(|v| v.id != id)
        {
            bail!(error(libc::ESTALE));
        }
        Ok(())
    }
    fn create_folder_in(&self, path: &str, _parent_id: Option<&str>) -> Result<Item> {
        self.create_folder(path)
    }
    /// Create exclusively and return the new directory's identity. Graph can
    /// use the POST response directly, without listing the parent again.
    fn create_folder(&self, path: &str) -> Result<Item> {
        self.mkdir(path)?;
        self.existing_folder(path)
    }
    fn existing_folder(&self, path: &str) -> Result<Item> {
        let (parent, name) = split(path);
        self.list(parent)?
            .remove(name)
            .filter(|item| item.folder && item.version.is_some())
            .ok_or_else(|| error(libc::EEXIST))
    }
    /// Child changes can advance a folder's version. Only follow the same
    /// folder at the original path, and never replace a destination.
    fn rename_folder(&self, from: &str, to: &str, expected: &Version) -> Result<Item> {
        let current = self.existing_folder(from)?;
        let version = current
            .version
            .filter(|v| current.folder && v.id == expected.id)
            .ok_or_else(|| error(libc::ESTALE))?;
        self.rename(from, to, &version, None)
    }

    /// Without a replacement, fail if another item occupies the destination.
    fn rename(
        &self,
        from: &str,
        to: &str,
        version: &Version,
        replace: Option<Replacement<'_>>,
    ) -> Result<Item>;
    /// A deferred move must never follow a destination directory that
    /// has been replaced since the request was queued.
    fn move_file(
        &self,
        from: &str,
        to: &str,
        version: &Version,
        parent_id: Option<&str>,
    ) -> Result<Item> {
        if let Some(id) = parent_id {
            let folder = self.existing_folder(split(to).0)?;
            if !folder.version.is_some_and(|v| v.id == id) {
                bail!(error(libc::ESTALE));
            }
        }
        self.rename(from, to, version, None)
    }
    fn remove_file(&self, path: &str, version: &Version) -> Result<()>;
}

pub fn check(current: Option<&Item>, expected: Option<&Version>) -> Result<()> {
    if current.is_some_and(|i| i.folder) || current.and_then(|i| i.version.as_ref()) != expected {
        bail!(error(libc::ESTALE));
    }
    Ok(())
}

pub fn split(path: &str) -> (&str, &str) {
    let (parent, name) = path.rsplit_once('/').expect("absolute mount path");
    (if parent.is_empty() { "/" } else { parent }, name)
}

pub fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// For experiments on a private, trusted directory. No credentials required.
pub struct Local(pub PathBuf);

// One synthetic delay per local backend operation, never on Graph or cache hits.
#[cfg(feature = "local-bench")]
fn bench_request(operation: &str) {
    static DELAY: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    let delay = DELAY.get_or_init(|| {
        let ms = std::env::var("PILVORA_BENCH_DELAY_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        Duration::from_millis(ms)
    });
    if !delay.is_zero() {
        event!("local-request {operation} delay_ms={}", delay.as_millis());
        std::thread::sleep(*delay);
    }
}

impl Local {
    fn entries(root: &Path) -> Result<Listing> {
        let mut entries = Listing::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if (kind.is_file() || kind.is_dir())
                && let Ok(name) = entry.file_name().into_string()
            {
                entries.insert(name, Self::item(&entry.path())?);
            }
        }
        Ok(entries)
    }
    pub(crate) fn path(&self, path: &str) -> Result<PathBuf> {
        let mut p = self.0.clone();
        for name in path.split('/').filter(|s| !s.is_empty()) {
            ensure!(valid_name(name), "Invalid component");
            p.push(name);
            if p.is_symlink() {
                bail!(error(libc::ELOOP));
            }
        }
        Ok(p)
    }

    pub(crate) fn item(p: &Path) -> Result<Item> {
        let m = p.symlink_metadata()?;
        ensure!(m.is_file() || m.is_dir(), "Unsupported file type");
        Ok(Item {
            shared: false,
            content: None,
            has_thumbnail: None,
            version: Some(Version {
                id: format!("{}:{}", m.dev(), m.ino()),
                etag: format!("{}:{}:{}", m.ctime(), m.ctime_nsec(), m.len()),
            }),
            folder: m.is_dir(),
            size: m.len(),
            modified: m.modified()?,
        })
    }
}

#[test]
fn checked_listing_rejects_fifo_without_waiting_for_writer() -> Result<()> {
    use rustix::fs::{CWD, Mode, mkfifoat};
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().into());
    mkfifoat(CWD, tmp.path().join("tree"), Mode::RUSR | Mode::WUSR)?;
    let (send, recv) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = send.send(drive.list_folder_id("/tree", "original").is_err());
    });
    assert!(recv.recv_timeout(Duration::from_secs(2))?);
    worker.join().unwrap();
    Ok(())
}

impl Drive for Local {
    fn upload_in(
        &self,
        path: &str,
        version: Option<&Version>,
        source: &Path,
        parent_id: Option<&str>,
    ) -> Result<Item> {
        if let Some(id) = parent_id {
            let folder = Self::item(&self.path(split(path).0)?)?;
            if !folder.folder || folder.version.is_none_or(|v| v.id != id) {
                bail!(error(libc::ESTALE));
            }
        }
        self.upload(path, version, source)
    }

    fn list_folder_id(&self, path: &str, id: &str) -> Result<(Listing, Shortcuts)> {
        #[cfg(feature = "local-bench")]
        bench_request("list_folder_id");
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        let folder = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(self.path(path)?)?;
        let meta = folder.metadata()?;
        ensure!(
            meta.is_dir() && format!("{}:{}", meta.dev(), meta.ino()) == id,
            FolderChanged
        );
        let root = PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd()));
        Ok((Self::entries(&root)?, Shortcuts::new()))
    }
    fn quota(&self) -> Result<Option<(u64, u64)>> {
        #[cfg(feature = "local-bench")]
        bench_request("quota");
        Ok(Some(space(&self.0)?))
    }
    fn remove_dir(&self, path: &str, version: &Version) -> Result<()> {
        #[cfg(feature = "local-bench")]
        bench_request("remove_dir");
        let p = self.path(path)?;
        let current = Self::item(&p)?;
        if !current.folder || current.version.as_ref().map(|v| &v.id) != Some(&version.id) {
            bail!(error(libc::ESTALE));
        }
        Ok(fs::remove_dir(p)?)
    }
    fn identity(&self) -> String {
        format!("local:{}", self.0.display())
    }

    fn list(&self, path: &str) -> Result<Listing> {
        #[cfg(feature = "local-bench")]
        bench_request("list");
        Self::entries(&self.path(path)?)
    }

    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()> {
        #[cfg(feature = "local-bench")]
        bench_request("download");
        let p = self.path(path)?;
        let _bytes = io::copy(&mut File::open(&p)?, dest)?;
        #[cfg(feature = "local-bench")]
        event!("local-content bytes={_bytes}");
        check(Some(&Self::item(&p)?), Some(version))
    }

    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        #[cfg(feature = "local-bench")]
        bench_request("read_range");
        let p = self.path(path)?;
        check(Some(&Self::item(&p)?), item.version.as_ref())?;
        File::open(&p)?.read_exact_at(dest, offset)?;
        #[cfg(feature = "local-bench")]
        event!("local-content bytes={}", dest.len());
        check(Some(&Self::item(&p)?), item.version.as_ref())
    }

    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        #[cfg(feature = "local-bench")]
        bench_request("upload");
        let p = self.path(path)?;
        let mut tmp = NamedTempFile::new_in(p.parent().unwrap())?;
        io::copy(&mut File::open(source)?, &mut tmp)?;
        tmp.as_file().set_modified(source.metadata()?.modified()?)?;
        tmp.as_file().sync_all()?;
        let current = p.try_exists()?.then(|| Self::item(&p)).transpose()?;
        check(current.as_ref(), version)?;
        if version.is_some() {
            tmp.persist(&p)?;
        } else {
            tmp.persist_noclobber(&p)?;
        }
        Self::item(&p)
    }

    fn set_modified(&self, path: &str, version: &Version, time: SystemTime) -> Result<Item> {
        #[cfg(feature = "local-bench")]
        bench_request("set_modified");
        let path = self.path(path)?;
        let file = File::open(&path)?;
        check(Some(&Self::item(&path)?), Some(version))?;
        file.set_modified(time)?;
        Self::item(&path)
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        #[cfg(feature = "local-bench")]
        bench_request("mkdir");
        Ok(fs::create_dir(self.path(path)?)?)
    }

    fn existing_folder(&self, path: &str) -> Result<Item> {
        #[cfg(feature = "local-bench")]
        bench_request("existing_folder");
        let item = Self::item(&self.path(path)?)?;
        if !item.folder {
            bail!(error(libc::EEXIST));
        }
        Ok(item)
    }

    fn rename(
        &self,
        from: &str,
        to: &str,
        version: &Version,
        replace: Option<Replacement<'_>>,
    ) -> Result<Item> {
        #[cfg(feature = "local-bench")]
        bench_request("rename");
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let from = self.path(from)?;
        let to = self.path(to)?;
        let source = Self::item(&from)?;
        if source.version.as_ref() != Some(version) {
            bail!(error(libc::ESTALE));
        }
        if let Some(replace) = replace {
            check(Some(&source), Some(version))?;
            check(Some(&Self::item(&to)?), Some(replace.target))?;
            fs::rename(from, &to)?;
        } else {
            renameat_with(CWD, from, CWD, &to, RenameFlags::NOREPLACE).map_err(io::Error::from)?;
        }
        Self::item(&to)
    }

    fn remove_file(&self, path: &str, version: &Version) -> Result<()> {
        #[cfg(feature = "local-bench")]
        bench_request("remove_file");
        let p = self.path(path)?;
        check(Some(&Self::item(&p)?), Some(version))?;
        Ok(fs::remove_file(p)?)
    }
}
